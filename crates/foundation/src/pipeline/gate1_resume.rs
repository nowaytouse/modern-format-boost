//! Reconstructable, per-file Gate 1 proofs. They never authorize Photos custody or deletion.
//! This cache has its own payload budget/TTL, using the shared per-cache numeric limits.

use super::verification::{PipelineCtx, WorkingCopyMarker};
use crate::db::mfb_sqlite_store::{self, NS_GATE1_PROOF};
use crate::metadata::XmpSidecarIndex;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

const RECEIPT_SCHEMA: i32 = 1;
const CHECK_SCHEMA: u32 = 1;
const MAINTENANCE_WRITES: usize = 256;

#[cfg(target_os = "macos")]
fn executing_worker_identity() -> io::Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    unsafe extern "C" {
        fn csops(
            pid: libc::pid_t,
            operation: libc::c_uint,
            data: *mut libc::c_void,
            size: usize,
        ) -> libc::c_int;
    }
    const CS_OPS_CDHASH: libc::c_uint = 5;
    // CS_OPS_CDHASH returns the kernel identity of this loaded image, not its current pathname.
    let mut loaded_cdhash = [0u8; 20];
    let pid = std::process::id().try_into().map_err(error)?;
    if unsafe {
        csops(
            pid,
            CS_OPS_CDHASH,
            loaded_cdhash.as_mut_ptr().cast(),
            loaded_cdhash.len(),
        )
    } != 0
    {
        return Ok(None);
    }
    let path = std::env::current_exe()?;
    let mut image = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let before = image.metadata()?;
    if !before.is_file() {
        return Ok(None);
    }
    let verified = std::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(&path)
        .output()?;
    if !verified.status.success() {
        return Ok(None);
    }
    let display = std::process::Command::new("/usr/bin/codesign")
        .args(["-d", "--verbose=4"])
        .arg(&path)
        .output()?;
    if !display.status.success() {
        return Ok(None);
    }
    let diagnostic = std::str::from_utf8(&display.stderr).map_err(error)?;
    let hashes = diagnostic
        .lines()
        .filter_map(|line| line.strip_prefix("CDHash="))
        .collect::<Vec<_>>();
    let loaded: String = loaded_cdhash
        .iter()
        .flat_map(|byte| {
            let digits = b"0123456789abcdef";
            [
                char::from(digits[usize::from(byte >> 4)]),
                char::from(digits[usize::from(byte & 15)]),
            ]
        })
        .collect();
    let at_path = std::fs::symlink_metadata(&path)?;
    if hashes.as_slice() != [loaded.as_str()]
        || at_path.file_type().is_symlink()
        || !same_open_file(&before, &at_path)?
    {
        return Ok(None);
    }
    let mut hash = blake3::Hasher::new();
    io::copy(&mut image, &mut hash)?;
    let after = image.metadata()?;
    let at_path = std::fs::symlink_metadata(&path)?;
    let mut still_loaded = [0u8; 20];
    if at_path.file_type().is_symlink()
        || !same_open_file(&before, &after)?
        || !same_open_file(&after, &at_path)?
        || unsafe {
            csops(
                pid,
                CS_OPS_CDHASH,
                still_loaded.as_mut_ptr().cast(),
                still_loaded.len(),
            )
        } != 0
        || still_loaded != loaded_cdhash
    {
        return Ok(None);
    }
    Ok(Some(hash.finalize().to_hex().to_string()))
}

#[cfg(target_os = "linux")]
fn executing_worker_identity() -> io::Result<Option<String>> {
    // This kernel-owned handle continues to identify the loaded executable after pathname replacement.
    let mut image = std::fs::File::open("/proc/self/exe")?;
    let before = image.metadata()?;
    let mut hash = blake3::Hasher::new();
    io::copy(&mut image, &mut hash)?;
    if !same_open_file(&before, &image.metadata()?)? {
        return Ok(None);
    }
    Ok(Some(hash.finalize().to_hex().to_string()))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn executing_worker_identity() -> io::Result<Option<String>> {
    Ok(None)
}

fn authority_digest(
    ctx: &PipelineCtx,
    marker: &WorkingCopyMarker,
    contract: &super::verification::FastImgProcessingContract,
    snapshot: &str,
    worker_blake3: &str,
) -> io::Result<String> {
    let bytes = serde_json::to_vec(&(
        CHECK_SCHEMA,
        &marker.started_at,
        &marker.src_dir,
        &marker.working_copy,
        &marker.strategy,
        marker.metadata_policy_version,
        contract,
        format!("{:?}", ctx.metadata_policy),
        format!("{:?}", ctx.output_format),
        snapshot,
        worker_blake3,
    ))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::other(error)
}

fn same_open_file(before: &std::fs::Metadata, after: &std::fs::Metadata) -> io::Result<bool> {
    let same = before.is_file()
        && after.is_file()
        && before.len() == after.len()
        && before.modified()? == after.modified()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(same
            && before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec())
    }
    #[cfg(windows)]
    {
        use crate::io_utils::windows_file_identity;
        Ok(same && windows_file_identity(before)? == windows_file_identity(after)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native file identity is unavailable",
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct FileProofInput {
    path: PathBuf,
    bytes: u64,
    blake3: String,
}

impl FileProofInput {
    fn capture(path: &Path) -> io::Result<Self> {
        let mut file = crate::io_utils::open_regular_input_leaf(path)?;
        let before = file.metadata()?;
        let mut hash = blake3::Hasher::new();
        io::copy(&mut file, &mut hash)?;
        let after = file.metadata()?;
        let at_path = std::fs::symlink_metadata(path)?;
        if at_path.file_type().is_symlink()
            || !same_open_file(&before, &after)?
            || !same_open_file(&after, &at_path)?
        {
            return Err(error(
                "Gate proof input changed while its complete content was hashed",
            ));
        }
        Ok(Self {
            path: path.to_owned(),
            bytes: after.len(),
            blake3: hash.finalize().to_hex().to_string(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ProofInputs {
    source: FileProofInput,
    output: FileProofInput,
    source_xmp: Option<FileProofInput>,
    output_xmp: Option<FileProofInput>,
}

/// Fresh full-file digest and filesystem identity for the current delivery attempt.
#[derive(Debug, Clone)]
pub struct FinalInputObservation {
    content: FileProofInput,
    metadata: std::fs::Metadata,
}

impl FinalInputObservation {
    /// # Errors
    /// Rejects links, non-regular files, failed reads and changes while hashing.
    pub fn capture(path: &Path) -> io::Result<Self> {
        let before = std::fs::symlink_metadata(path)?;
        if !before.is_file() || before.file_type().is_symlink() {
            return Err(error(
                "final verification input must be a regular non-symlink file",
            ));
        }
        let content = FileProofInput::capture(path)?;
        let metadata = std::fs::symlink_metadata(path)?;
        if !same_open_file(&before, &metadata)? {
            return Err(error("final verification input changed during observation"));
        }
        Ok(Self { content, metadata })
    }

    /// # Errors
    /// Rejects changes to the observed entry or its bytes on a fresh read.
    pub fn verify_unchanged(&self) -> io::Result<()> {
        let current = Self::capture(&self.content.path)?;
        self.verify_matches(&current)
    }

    fn verify_matches(&self, current: &Self) -> io::Result<()> {
        if current.content != self.content || !same_open_file(&self.metadata, &current.metadata)? {
            return Err(error(format!(
                "final verification input content or filesystem metadata changed: {}",
                self.content.path.display()
            )));
        }
        Ok(())
    }

    #[must_use]
    pub fn blake3(&self) -> &str {
        &self.content.blake3
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.content.path
    }

    pub(crate) const fn metadata(&self) -> &std::fs::Metadata {
        &self.metadata
    }

    pub(crate) fn verify_open_file(&self, file: &std::fs::File) -> io::Result<()> {
        if !same_open_file(&self.metadata, &file.metadata()?)? {
            return Err(error("opened file no longer matches its observed identity"));
        }
        Ok(())
    }
}

/// Observe complete bytes from a regular file under a non-linked source path.
/// # Errors
/// Refuses unsafe paths, read failures and changes during the observation.
pub fn retained_source_blake3(root: &Path, relative: &Path) -> io::Result<String> {
    retained_source_observation(root, relative).map(|observation| observation.content.blake3)
}

pub(crate) fn retained_source_observation(
    root: &Path,
    relative: &Path,
) -> io::Result<FinalInputObservation> {
    if !std::fs::symlink_metadata(root)?.is_dir() || relative.as_os_str().is_empty() {
        return Err(error(
            "retained source requires a real root and a relative file path",
        ));
    }
    super::verification::validate_no_symlink_components(root, relative).map_err(error)?;
    let path = root.join(relative);
    let observation = FinalInputObservation::capture(&path)?;
    super::verification::validate_no_symlink_components(root, relative).map_err(error)?;
    Ok(observation)
}

/// Current-attempt observations bind fresh checks to the files later removed.
/// This contains no reusable check results and is never serialized.
pub struct FinalVerificationInputs {
    outputs_by_source: BTreeMap<PathBuf, PathBuf>,
    files: BTreeMap<PathBuf, FinalInputObservation>,
    absent_sources: BTreeSet<PathBuf>,
    absent_parents: BTreeSet<PathBuf>,
    sidecars: XmpSidecarIndex,
    sidecar_by_media: BTreeMap<PathBuf, Option<PathBuf>>,
}

impl std::fmt::Debug for FinalVerificationInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FinalVerificationInputs")
            .field("observed_files", &self.files.len())
            .field("authorized_absences", &self.absent_sources.len())
            .finish_non_exhaustive()
    }
}

impl FinalVerificationInputs {
    pub(crate) fn verify_observation(&self, observed: &FinalInputObservation) -> io::Result<()> {
        self.files
            .get(&observed.content.path)
            .ok_or_else(|| error("cleanup file was not observed by the final gate"))?
            .verify_matches(observed)
    }

    /// `absent_sources` must already have passed the caller's historical cleanup admission.
    pub fn capture(ctx: &PipelineCtx, absent_sources: &BTreeSet<String>) -> io::Result<Self> {
        if absent_sources
            .iter()
            .any(|source| !ctx.blake3_log.contains_key(source))
        {
            return Err(error("final verification absence has no source mapping"));
        }
        let mut outputs_by_source = BTreeMap::new();
        let mut expected = BTreeMap::new();
        let mut absent = BTreeSet::new();
        for (source, entry) in &ctx.blake3_log {
            super::verification::validate_marker_relative_path("source path", source)
                .map_err(error)?;
            let output = entry
                .out_rel
                .as_deref()
                .ok_or_else(|| error("final verification requires an explicit output mapping"))?;
            super::verification::validate_marker_relative_path("output path", output)
                .map_err(error)?;
            let source_path = ctx.src_dir.join(source);
            let output_path = ctx.working_copy.join(output);
            outputs_by_source.insert(source_path.clone(), output_path.clone());
            if absent_sources.contains(source) {
                require_absent(&source_path)?;
                absent.insert(source_path);
            } else if expected.insert(source_path, &entry.src).is_some() {
                return Err(error("final verification source mapping is ambiguous"));
            }
            if expected.insert(output_path, &entry.out).is_some() {
                return Err(error("final verification output mapping is ambiguous"));
            }
        }
        let mut paths = expected.keys().cloned().collect::<Vec<_>>();
        let mut absent_parents = BTreeSet::new();
        let mut sidecar_by_media = BTreeMap::new();
        for path in &absent {
            let parent = crate::media_conversion_gate::path_parent_or_dot(path);
            match std::fs::symlink_metadata(parent) {
                Ok(metadata) if metadata.is_dir() => paths.push(path.clone()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    absent_parents.insert(parent.to_path_buf());
                    sidecar_by_media.insert(path.clone(), None);
                }
                Ok(_) => return Err(error("absent source parent is not a regular directory")),
                Err(e) => return Err(e),
            }
        }
        let sidecars = XmpSidecarIndex::capture(&paths)?;
        let mut files = BTreeMap::new();
        for (path, expected_hash) in expected {
            let observed = FinalInputObservation::capture(&path)?;
            if expected_hash.is_empty() || observed.content.blake3 != *expected_hash {
                return Err(error(format!(
                    "final verification input differs from its BLAKE3 manifest: {}",
                    path.display()
                )));
            }
            files.insert(path, observed);
        }
        for path in paths {
            let selected = sidecars.find(&path)?;
            if let Some(sidecar) = &selected {
                let std::collections::btree_map::Entry::Vacant(slot) = files.entry(sidecar.clone())
                else {
                    return Err(error(format!(
                        "XMP is shared by multiple final verification inputs: {}",
                        sidecar.display()
                    )));
                };
                slot.insert(FinalInputObservation::capture(sidecar)?);
            }
            sidecar_by_media.insert(path, selected);
        }
        Ok(Self {
            outputs_by_source,
            files,
            absent_sources: absent,
            absent_parents,
            sidecars,
            sidecar_by_media,
        })
    }

    pub fn verify_unchanged(&self) -> io::Result<()> {
        self.sidecars.verify_unchanged()?;
        for path in self.absent_sources.iter().chain(&self.absent_parents) {
            require_absent(path)?;
        }
        for observed in self.files.values() {
            observed.verify_unchanged()?;
        }
        Ok(())
    }

    /// Re-read only this deletion's inputs; earlier authorized removals are expected.
    pub fn verify_pair(&self, source: &Path, output: &Path) -> io::Result<()> {
        self.verified_xmp(source)?;
        self.verify_pair_after_source_xmp(source, output)
    }

    pub(crate) fn verified_xmp(&self, path: &Path) -> io::Result<Option<PathBuf>> {
        let parent = crate::media_conversion_gate::path_parent_or_dot(path);
        let selected = if self.absent_parents.contains(parent) {
            require_absent(parent)?;
            None
        } else {
            self.sidecars
                .scan_for_unlink(path, crate::metadata::find_xmp_sidecar)?
        };
        self.confirm_xmp(path, selected.as_deref())?;
        Ok(selected)
    }

    pub(crate) fn verified_companions(
        &self,
        path: &Path,
    ) -> io::Result<crate::metadata::AdjacentSidecars> {
        let selected = self
            .sidecars
            .scan_for_unlink(path, crate::metadata::find_xmp_and_aae)?;
        self.confirm_xmp(path, selected.xmp.as_deref())?;
        Ok(selected)
    }

    fn confirm_xmp(&self, path: &Path, selected: Option<&Path>) -> io::Result<()> {
        let admitted = self
            .sidecar_by_media
            .get(path)
            .ok_or_else(|| error("final XMP selection is absent"))?;
        if admitted.as_deref() != selected {
            return Err(error(format!(
                "XMP selection changed after final verification: {}",
                path.display()
            )));
        }
        if let Some(sidecar) = admitted {
            self.files
                .get(sidecar)
                .ok_or_else(|| error("final XMP observation is absent"))?
                .verify_unchanged()?;
        }
        Ok(())
    }

    /// The unlink path already discovers the source XMP immediately before removal.
    pub(crate) fn verify_pair_after_source_xmp(
        &self,
        source: &Path,
        output: &Path,
    ) -> io::Result<()> {
        self.verify_pair_files(source, output)?;
        self.verified_xmp(output)?;
        Ok(())
    }

    fn verify_probe_pair(&self, source: &Path, output: &Path) -> io::Result<()> {
        self.verify_pair_files(source, output)?;
        for media in [source, output] {
            self.confirm_xmp(media, self.sidecars.find(media)?.as_deref())?;
        }
        Ok(())
    }

    pub(crate) fn verify_pair_files(&self, source: &Path, output: &Path) -> io::Result<()> {
        if self.outputs_by_source.get(source).map(PathBuf::as_path) != Some(output) {
            return Err(error(
                "source and output do not match the final verification manifest",
            ));
        }
        for path in [source, output] {
            if let Some(observed) = self.files.get(path) {
                observed.verify_unchanged()?;
            } else if path == source && self.absent_sources.contains(path) {
                require_absent(path)?;
            } else {
                return Err(error(
                    "source deletion has no current-attempt input observation",
                ));
            }
        }
        Ok(())
    }
}

fn require_absent(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(error(
            "a previously removed source reappeared during final verification",
        )),
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CachedPass {
    schema: i32,
    check_schema: u32,
    authority: String,
    check: String,
    inputs: ProofInputs,
}

/// Advisory successes shared only by work-phase passes in one running task.
///
/// These are not validator authority or deletion receipts: the final delivery
/// phase must run fresh, even when all current input hashes match this memo.
#[derive(Debug, Default)]
pub struct Gate1WorkProofs {
    entries: RefCell<BTreeMap<String, (Vec<u8>, u64)>>,
    payload_bytes: Cell<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProofReusePolicy {
    Allowed,
    Disabled,
}

impl Gate1WorkProofs {
    fn remove(&self, key: &str) {
        if let Some((_, bytes)) = self.entries.borrow_mut().remove(key) {
            self.payload_bytes
                .set(self.payload_bytes.get().saturating_sub(bytes));
        }
    }

    fn remember(&self, key: String, inputs: &ProofInputs) -> io::Result<()> {
        let payload = serde_json::to_vec(inputs).map_err(error)?;
        let limit = crate::runtime_config::active()
            .map_or_else(crate::runtime_config::CachePolicy::default, |config| {
                config.cache
            })
            .path_tree_max_bytes;
        self.remove(&key);
        let bytes = u64::try_from(payload.len()).map_err(error)?;
        if bytes <= limit.saturating_sub(self.payload_bytes.get()) {
            self.entries.borrow_mut().insert(key, (payload, bytes));
            self.payload_bytes.set(self.payload_bytes.get() + bytes);
        } else {
            tracing::debug!(target: "verification_gate_resume", payload_bytes = bytes, limit,
                "advisory work result exceeds remaining memo budget; later passes will verify it fresh");
        }
        Ok(())
    }
}

pub(crate) struct Gate1ProofCache<'a> {
    context: &'a PipelineCtx,
    connection: Option<Connection>,
    authority: Option<String>,
    work: Option<&'a Gate1WorkProofs>,
    sidecars: XmpSidecarIndex,
    sources_by_output: BTreeMap<PathBuf, &'a str>,
    reused: Cell<usize>,
    fresh: Cell<usize>,
    invalidated: Cell<usize>,
    writes: Cell<usize>,
    reuse_policy: ProofReusePolicy,
    uncached_scope: Option<crate::common_utils::UncachedVerificationScope>,
    final_inputs: Option<FinalVerificationInputs>,
}

impl<'a> Gate1ProofCache<'a> {
    pub(crate) fn for_marker_with_work(
        ctx: &'a PipelineCtx,
        marker: &WorkingCopyMarker,
        work: &'a Gate1WorkProofs,
    ) -> io::Result<Option<Self>> {
        let mut cache = Self::for_marker(ctx, marker)?;
        if let Some(cache) = &mut cache
            && cache.authority.is_none()
            && cache.reuse_policy != ProofReusePolicy::Disabled
        {
            cache.work = Some(work);
        }
        Ok(cache)
    }

    /// Keep the phase namespace index while bypassing every prior proof.
    pub(crate) fn fresh_for_marker(
        ctx: &'a PipelineCtx,
        marker: &WorkingCopyMarker,
    ) -> io::Result<Option<Self>> {
        if !Self::validate_context(ctx, marker)? {
            return Err(error(
                "final verification requires complete explicit source/output mappings",
            ));
        }
        let scope = crate::common_utils::UncachedVerificationScope::new().map_err(error)?;
        let mut fresh = Self::new(ctx, None)?;
        fresh.final_inputs = Some(FinalVerificationInputs::capture(ctx, &BTreeSet::new())?);
        fresh.uncached_scope = Some(scope);
        Ok(Some(fresh))
    }

    fn validate_context(ctx: &PipelineCtx, marker: &WorkingCopyMarker) -> io::Result<bool> {
        if ctx.src_dir != marker.src_dir
            || ctx.working_copy != marker.working_copy
            || ctx.blake3_log != marker.blake3_log
        {
            return Err(error("Gate 1 resume context differs from its task marker"));
        }
        Ok(ctx.blake3_log.values().all(|entry| entry.out_rel.is_some()))
    }

    pub(crate) fn for_marker(
        ctx: &'a PipelineCtx,
        marker: &WorkingCopyMarker,
    ) -> io::Result<Option<Self>> {
        if crate::common_utils::verification_cache_disabled() {
            return Self::fresh_for_marker(ctx, marker);
        }
        if !Self::validate_context(ctx, marker)? {
            tracing::info!(target: "verification_gate_resume", "Gate 1 has no explicit complete output mapping; using the existing full verification path");
            return Ok(None);
        }
        let authority = match (
            &marker.processing_contract,
            &marker.tool_snapshot_identity,
            crate::common_utils::active_tool_snapshot(),
        ) {
            (Some(contract), Some(saved), Some(active)) if saved == &active.identity => {
                contract.validate(&marker.strategy).map_err(error)?;
                crate::common_utils::verify_tool_runtime_snapshot().map_err(error)?;
                let worker = match executing_worker_identity() {
                    Ok(Some(worker)) => worker,
                    Ok(None) => {
                        tracing::warn!(target: "verification_gate_resume", "Loaded worker identity could not be proven against its current executable; Gate 1 will run fully without reusable proofs");
                        return Self::new(ctx, None).map(Some);
                    }
                    Err(error) => {
                        tracing::warn!(target: "verification_gate_resume", reason = %error, "Loaded worker identity is unavailable; Gate 1 will run fully without reusable proofs");
                        return Self::new(ctx, None).map(Some);
                    }
                };
                Some(authority_digest(ctx, marker, contract, saved, &worker)?)
            }
            (Some(_), Some(saved), Some(active)) if saved != &active.identity => {
                return Err(error(
                    "Gate 1 resume tool authority differs from the saved task",
                ));
            }
            _ => {
                tracing::info!(target: "verification_gate_resume", "Gate 1 has no complete bound resume authority; no persistent proof will be reused");
                None
            }
        };
        Self::new(ctx, authority).map(Some)
    }

    fn new(ctx: &'a PipelineCtx, authority: Option<String>) -> io::Result<Self> {
        let reuse_policy = if crate::common_utils::verification_cache_disabled() {
            ProofReusePolicy::Disabled
        } else {
            ProofReusePolicy::Allowed
        };
        let authority = if reuse_policy == ProofReusePolicy::Disabled {
            None
        } else {
            authority
        };
        let mut paths = Vec::with_capacity(ctx.blake3_log.len().saturating_mul(2));
        let mut sources_by_output = BTreeMap::new();
        for (source, entry) in &ctx.blake3_log {
            let output = ctx
                .working_copy
                .join(entry.out_rel.as_deref().ok_or_else(|| {
                    error("Gate 1 reusable proof requires an explicit output mapping")
                })?);
            paths.push(ctx.src_dir.join(source));
            paths.push(output.clone());
            if sources_by_output.insert(output, source.as_str()).is_some() {
                return Err(error("Gate 1 resume output mapping is ambiguous"));
            }
        }
        let sidecars = XmpSidecarIndex::capture(&paths)?;
        let connection = if authority.is_some() {
            let conn = mfb_sqlite_store::open_cache_store_connection().map_err(error)?;
            maintain(&conn)?;
            Some(conn)
        } else {
            None
        };
        Ok(Self {
            context: ctx,
            connection,
            authority,
            work: None,
            sidecars,
            sources_by_output,
            reused: Cell::new(0),
            fresh: Cell::new(0),
            invalidated: Cell::new(0),
            writes: Cell::new(0),
            reuse_policy,
            uncached_scope: None,
            final_inputs: None,
        })
    }

    pub(crate) const fn sidecars(&self) -> &XmpSidecarIndex {
        &self.sidecars
    }

    #[cfg(test)]
    pub(super) fn for_tests(ctx: &'a PipelineCtx, authority: &str) -> io::Result<Self> {
        Self::new(ctx, Some(authority.to_owned()))
    }

    #[cfg(test)]
    pub(super) const fn counts(&self) -> (usize, usize, usize) {
        (self.reused.get(), self.fresh.get(), self.invalidated.get())
    }

    pub(crate) fn source_for_output(&self, output: &Path) -> io::Result<PathBuf> {
        self.sources_by_output
            .get(output)
            .map(|source| self.context.src_dir.join(source))
            .ok_or_else(|| error("Gate 1 resume output has no unique source mapping"))
    }

    fn inputs(&self, source: &Path, output: &Path) -> io::Result<ProofInputs> {
        let rel = self
            .sources_by_output
            .get(output)
            .ok_or_else(|| error("Gate 1 proof output mapping is absent"))?;
        if self.context.src_dir.join(rel) != source {
            return Err(error("Gate 1 proof source mapping changed"));
        }
        let expected = &self.context.blake3_log[*rel];
        let inputs = ProofInputs {
            source: FileProofInput::capture(source)?,
            output: FileProofInput::capture(output)?,
            source_xmp: self
                .sidecars
                .find(source)?
                .as_deref()
                .map(FileProofInput::capture)
                .transpose()?,
            output_xmp: self
                .sidecars
                .find(output)?
                .as_deref()
                .map(FileProofInput::capture)
                .transpose()?,
        };
        if inputs.source.blake3 != expected.src || inputs.output.blake3 != expected.out {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Gate 1 proof inputs differ from the current source/output BLAKE3 manifest",
            ));
        }
        Ok(inputs)
    }

    pub(crate) fn verify(
        &self,
        check: &str,
        source: &Path,
        output: &Path,
        probe: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        crate::batch_control::checkpoint().map_err(error)?;
        if self.reuse_policy == ProofReusePolicy::Disabled
            || crate::common_utils::verification_cache_disabled()
        {
            crate::common_utils::verify_tool_runtime().map_err(error)?;
            let inputs = self.final_inputs.as_ref().ok_or_else(|| {
                error("cache-disabled verification requires current-attempt input observations")
            })?;
            inputs.verify_probe_pair(source, output)?;
            probe()?;
            crate::batch_control::checkpoint().map_err(error)?;
            crate::common_utils::verify_tool_runtime().map_err(error)?;
            inputs.verify_probe_pair(source, output)?;
            self.fresh.set(self.fresh.get() + 1);
            return Ok(());
        }
        let (Some(authority), Some(conn)) = (&self.authority, &self.connection) else {
            if let Some(work) = self.work {
                return self.verify_work(work, check, source, output, probe);
            }
            probe()?;
            self.fresh.set(self.fresh.get() + 1);
            return Ok(());
        };
        crate::common_utils::verify_tool_runtime().map_err(error)?;
        let inputs = self.inputs(source, output)?;
        let key =
            blake3::hash(&serde_json::to_vec(&(authority, check, source, output)).map_err(error)?)
                .to_hex()
                .to_string();
        if let Some(bytes) = mfb_sqlite_store::read_blob(conn, NS_GATE1_PROOF, &key, RECEIPT_SCHEMA)
            .map_err(error)?
        {
            let saved: CachedPass = serde_json::from_slice(&bytes).map_err(error)?;
            if saved.schema == RECEIPT_SCHEMA
                && saved.check_schema == CHECK_SCHEMA
                && saved.authority == *authority
                && saved.check == check
                && saved.inputs == inputs
            {
                self.reused.set(self.reused.get() + 1);
                tracing::debug!(target: "verification_gate_resume", check, "reused Gate 1 proof after fresh complete input hashes");
                return Ok(());
            }
            self.invalidated.set(self.invalidated.get() + 1);
        }
        probe()?;
        crate::batch_control::checkpoint().map_err(error)?;
        crate::common_utils::verify_tool_runtime().map_err(error)?;
        if inputs != self.inputs(source, output)? {
            return Err(error(
                "Gate 1 proof inputs changed during verification; no pass was saved",
            ));
        }
        let receipt = CachedPass {
            schema: RECEIPT_SCHEMA,
            check_schema: CHECK_SCHEMA,
            authority: authority.clone(),
            check: check.to_owned(),
            inputs,
        };
        let payload = serde_json::to_vec(&receipt).map_err(error)?;
        let now = chrono::Utc::now().timestamp();
        mfb_sqlite_store::upsert_blob(
            conn,
            NS_GATE1_PROOF,
            &key,
            RECEIPT_SCHEMA,
            self.context.src_dir.to_str(),
            &payload,
            now,
        )
        .map_err(error)?;
        self.fresh.set(self.fresh.get() + 1);
        self.writes.set(self.writes.get() + 1);
        if self.writes.get().is_multiple_of(MAINTENANCE_WRITES) {
            maintain(conn)?;
        }
        Ok(())
    }

    fn verify_work(
        &self,
        work: &Gate1WorkProofs,
        check: &str,
        source: &Path,
        output: &Path,
        probe: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        crate::common_utils::verify_tool_runtime().map_err(error)?;
        let inputs = self.inputs(source, output)?;
        let key = blake3::hash(
            &serde_json::to_vec(&(
                CHECK_SCHEMA,
                check,
                source,
                output,
                format!("{:?}", self.context.metadata_policy),
                format!("{:?}", self.context.output_format),
            ))
            .map_err(error)?,
        )
        .to_hex()
        .to_string();
        let saved = work
            .entries
            .borrow()
            .get(&key)
            .map(|(payload, _)| serde_json::from_slice::<ProofInputs>(payload))
            .transpose()
            .map_err(error)?;
        if let Some(saved) = saved {
            if saved == inputs {
                self.reused.set(self.reused.get() + 1);
                tracing::debug!(target: "verification_gate_resume", check,
                    "reused advisory work-phase result after fresh complete input hashes; final fresh verification remains required");
                return Ok(());
            }
            work.remove(&key);
            self.invalidated.set(self.invalidated.get() + 1);
        }
        probe()?;
        crate::batch_control::checkpoint().map_err(error)?;
        crate::common_utils::verify_tool_runtime().map_err(error)?;
        if inputs != self.inputs(source, output)? {
            return Err(error(
                "Gate 1 work inputs changed during verification; no result was saved",
            ));
        }
        work.remember(key, &inputs)?;
        self.fresh.set(self.fresh.get() + 1);
        Ok(())
    }

    pub(crate) fn finish(&self) -> io::Result<()> {
        self.sidecars.verify_unchanged()?;
        if self.reuse_policy == ProofReusePolicy::Disabled
            || crate::common_utils::verification_cache_disabled()
        {
            if self.connection.is_some()
                || self.authority.is_some()
                || self.work.is_some()
                || self.reused.get() != 0
                || self.writes.get() != 0
            {
                return Err(error("final verification cache-disabled invariant failed"));
            }
            self.final_inputs
                .as_ref()
                .ok_or_else(|| error("final verification input observations are absent"))?
                .verify_unchanged()?;
            tracing::info!(target: "verification_gate_resume", cache_policy = "disabled", tool_health_cache = "disabled", fresh = self.fresh.get(), proof_cache_reads = 0, proof_cache_writes = 0, reused = 0,
                "Final Gate 2 performed fresh probes without reading or writing proof caches");
            return Ok(());
        }
        if self.authority.is_some() {
            crate::common_utils::verify_tool_runtime_snapshot().map_err(error)?;
        }
        if let Some(conn) = &self.connection {
            maintain(conn)?;
        }
        tracing::info!(target: "verification_gate_resume", reused = self.reused.get(), fresh = self.fresh.get(), invalidated = self.invalidated.get(),
            advisory_work_memo = self.work.is_some(), persistent_authority = self.authority.is_some(),
            "Gate 1 proof cache: reused results are not fresh checks; count, size, BLAKE3 and applicable filesystem metadata checks are never reused");
        Ok(())
    }
}

fn maintain(conn: &Connection) -> io::Result<()> {
    let policy = crate::runtime_config::active()
        .map_or_else(crate::runtime_config::CachePolicy::default, |config| {
            config.cache
        });
    maintain_at(conn, policy, chrono::Utc::now().timestamp())
}

fn maintain_at(
    conn: &Connection,
    policy: crate::runtime_config::CachePolicy,
    now: i64,
) -> io::Result<()> {
    policy.validate().map_err(error)?;
    let ttl = i64::try_from(policy.path_tree_ttl_seconds).map_err(error)?;
    let max_bytes = i64::try_from(policy.path_tree_max_bytes).map_err(error)?;
    conn.execute(
        "DELETE FROM blob_store WHERE namespace=?1 AND (updated_at<=?2 OR updated_at>?3)",
        params![NS_GATE1_PROOF, now.saturating_sub(ttl), now],
    )
    .map_err(error)?;
    conn.execute("DELETE FROM blob_store WHERE namespace=?1 AND cache_key IN (
        SELECT cache_key FROM (SELECT cache_key,SUM(length(payload)) OVER (
        ORDER BY updated_at DESC,cache_key DESC) AS retained_bytes FROM blob_store WHERE namespace=?1)
        WHERE retained_bytes>?2)", params![NS_GATE1_PROOF, max_bytes]).map_err(error)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn isolate_final_verification_test(name: &str) -> io::Result<bool> {
    if std::env::var("MFB_TEST_FINAL_VERIFICATION_CHILD")
        .ok()
        .as_deref()
        == Some(name)
    {
        return Ok(true);
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", name, "--nocapture"])
        .env("MFB_TEST_FINAL_VERIFICATION_CHILD", name)
        .output()?;
    if !output.status.success() {
        return Err(error(format!(
            "isolated final verification regression failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::super::verification::{
        Blake3Entry, FastImgEncodingParameters, FastImgProcessingContract,
    };
    use super::*;

    fn fixture(root: &Path) -> io::Result<(PipelineCtx, PathBuf, PathBuf)> {
        let source_root = root.join("source");
        let output_root = root.join("output");
        std::fs::create_dir_all(&source_root)?;
        std::fs::create_dir_all(&output_root)?;
        let source = source_root.join("a.jpeg");
        let output = output_root.join("a.JXL");
        std::fs::write(&source, b"synthetic source")?;
        std::fs::write(&output, b"synthetic output")?;
        let ctx = PipelineCtx {
            src_dir: source_root,
            working_copy: output_root,
            blake3_log: BTreeMap::from([(
                "a.jpeg".into(),
                Blake3Entry {
                    out_rel: Some("a.JXL".into()),
                    src: FileProofInput::capture(&source)?.blake3,
                    out: FileProofInput::capture(&output)?.blake3,
                    library_asset: None,
                },
            )]),
            expected_count: 1,
            library_handle: None,
            metadata_policy: crate::metadata::MetadataOutputPolicy::Preserve,
            output_format: Some(crate::image::format_detect::FormatKind::Jxl),
        };
        Ok((ctx, source, output))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gate1_worker_identity_subprocess() -> io::Result<()> {
        let Some(directory) = std::env::var_os("MFB_GATE_WORKER_ID_TEST_DIR") else {
            return Ok(());
        };
        let directory = PathBuf::from(directory);
        let initial = executing_worker_identity()?
            .ok_or_else(|| error("test worker has no verified loaded identity"))?;
        std::fs::write(directory.join("ready"), initial)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !directory.join("replaced").exists() {
            if std::time::Instant::now() >= deadline {
                return Err(error("test worker replacement was not published"));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let after = executing_worker_identity()?;
        std::fs::write(
            directory.join("result"),
            if after.is_none() {
                "disabled"
            } else {
                "incorrectly trusted replacement"
            },
        )?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn gate1_resume_worker_identity_rejects_atomically_replaced_executable() -> io::Result<()> {
        use std::process::{Command, Stdio};
        let temp = tempfile::tempdir()?;
        let worker = temp.path().join("worker");
        std::fs::copy(std::env::current_exe()?, &worker)?;
        let helper = format!(
            "{}::gate1_worker_identity_subprocess",
            module_path!().split_once("::").unwrap().1
        );
        let mut child = Command::new(&worker)
            .args(["--exact", &helper, "--nocapture"])
            .env("MFB_GATE_WORKER_ID_TEST_DIR", temp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !temp.path().join("ready").exists() {
            if child.try_wait()?.is_some() || std::time::Instant::now() >= deadline {
                if child.try_wait()?.is_none() {
                    child.kill()?;
                }
                let diagnostics = child.wait_with_output()?;
                return Err(error(format!(
                    "test worker did not establish its loaded identity: {} {}",
                    String::from_utf8_lossy(&diagnostics.stdout),
                    String::from_utf8_lossy(&diagnostics.stderr)
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let replacement = temp.path().join("replacement");
        std::fs::copy("/usr/bin/true", &replacement)?;
        std::fs::rename(&replacement, &worker)?;
        std::fs::write(temp.path().join("replaced"), b"replaced")?;
        while !temp.path().join("result").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if !temp.path().join("result").exists() {
            if child.try_wait()?.is_none() {
                child.kill()?;
            }
            child.wait()?;
            return Err(error(
                "test worker did not finish its replacement identity check",
            ));
        }
        assert_eq!(
            std::fs::read_to_string(temp.path().join("result"))?,
            "disabled"
        );
        assert!(child.wait_with_output()?.status.success());
        Ok(())
    }

    #[test]
    fn gate1_resume_legacy_missing_authority_or_mapping_uses_full_verification() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut ctx, _, _) = fixture(temp.path())?;
        let mut marker = WorkingCopyMarker::new(ctx.src_dir.clone(), ctx.working_copy.clone(), 1);
        marker.blake3_log = ctx.blake3_log.clone();
        let uncached = Gate1ProofCache::for_marker(&ctx, &marker)?.unwrap();
        assert!(uncached.connection.is_none());
        assert!(uncached.authority.is_none());
        drop(uncached);
        ctx.blake3_log.get_mut("a.jpeg").unwrap().out_rel = None;
        ctx.output_format = Some(crate::image::format_detect::FormatKind::Avif);
        marker.blake3_log = ctx.blake3_log.clone();
        marker.strategy = "avif".into();
        assert!(Gate1ProofCache::for_marker(&ctx, &marker)?.is_none());
        let old = super::super::verification::Gate1Local
            .run_with_error_mode(&ctx, crate::BatchErrorMode::LogAndContinue);
        let new = super::super::verification::Gate1Local.run_with_error_mode_and_resume(
            &ctx,
            crate::BatchErrorMode::LogAndContinue,
            &marker,
        );
        assert_eq!(old.checks, new.checks);
        assert_eq!(old.passed, new.passed);
        Ok(())
    }

    #[test]
    fn gate1_work_memo_reuses_filtered_pass_but_final_mode_always_probes() -> io::Result<()> {
        if !isolate_final_verification_test(
            "pipeline::gate1_resume::tests::gate1_work_memo_reuses_filtered_pass_but_final_mode_always_probes",
        )? {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let (mut ctx, source, output) = fixture(temp.path())?;
        let second_source = ctx.src_dir.join("b.jpeg");
        let second_output = ctx.working_copy.join("b.JXL");
        std::fs::write(&second_source, b"second source")?;
        std::fs::write(&second_output, b"second output")?;
        ctx.blake3_log.insert(
            "b.jpeg".into(),
            Blake3Entry {
                out_rel: Some("b.JXL".into()),
                src: FileProofInput::capture(&second_source)?.blake3,
                out: FileProofInput::capture(&second_output)?.blake3,
                library_asset: None,
            },
        );
        ctx.expected_count = 2;
        let mut marker = WorkingCopyMarker::new(ctx.src_dir.clone(), ctx.working_copy.clone(), 2);
        marker.blake3_log = ctx.blake3_log.clone();
        let work = Gate1WorkProofs::default();
        let calls = Cell::new(0);
        let probe = || {
            calls.set(calls.get() + 1);
            Ok(())
        };
        let first = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        first.verify("decode", &source, &output, probe)?;
        first.verify("decode", &second_source, &second_output, probe)?;
        first.finish()?;
        assert_eq!(calls.get(), 2);
        drop(first);

        ctx.blake3_log.remove("b.jpeg");
        ctx.expected_count = 1;
        marker.blake3_log = ctx.blake3_log.clone();
        let filtered = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        filtered.verify("decode", &source, &output, probe)?;
        filtered.finish()?;
        assert_eq!(filtered.counts(), (1, 0, 0));
        assert_eq!(calls.get(), 2);
        drop(filtered);

        let fresh = Gate1ProofCache::fresh_for_marker(&ctx, &marker)?.unwrap();
        fresh.verify("decode", &source, &output, probe)?;
        fresh.verify("decode", &source, &output, probe)?;
        fresh.finish()?;
        assert_eq!(fresh.counts(), (0, 2, 0));
        assert!(fresh.connection.is_none() && fresh.authority.is_none() && fresh.work.is_none());
        assert_eq!(calls.get(), 4);
        Ok(())
    }

    #[test]
    fn final_disabled_policy_ignores_warm_receipts_and_rejects_probe_mutations() -> io::Result<()> {
        if !isolate_final_verification_test(
            "pipeline::gate1_resume::tests::final_disabled_policy_ignores_warm_receipts_and_rejects_probe_mutations",
        )? {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let _store = crate::db::mfb_sqlite_store::set_test_store_path_for_tests(
            temp.path().join("store.sqlite"),
        );
        let (ctx, source, output) = fixture(temp.path())?;
        let mut marker = WorkingCopyMarker::new(ctx.src_dir.clone(), ctx.working_copy.clone(), 1);
        marker.blake3_log = ctx.blake3_log.clone();
        let persistent = Gate1ProofCache::for_tests(&ctx, "warm-final-regression")?;
        persistent.verify("decode", &source, &output, || Ok(()))?;
        persistent.verify("decode", &source, &output, || {
            panic!("persistent receipt should be warm")
        })?;
        assert_eq!(persistent.counts(), (1, 1, 0));
        drop(persistent);
        let work = Gate1WorkProofs::default();
        let memo = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        memo.verify("decode", &source, &output, || Ok(()))?;
        memo.verify("decode", &source, &output, || {
            panic!("work memo should be warm")
        })?;
        assert_eq!(memo.counts(), (1, 1, 0));
        drop(memo);
        let fresh = Gate1ProofCache::fresh_for_marker(&ctx, &marker)?.unwrap();
        let calls = Cell::new(0);
        assert!(
            fresh
                .verify("decode", &source, &output, || {
                    calls.set(calls.get() + 1);
                    Err(error("the current decoder rejected this input"))
                })
                .is_err()
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(fresh.counts(), (0, 0, 0));
        assert!(fresh.connection.is_none() && fresh.authority.is_none() && fresh.work.is_none());
        let nested = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        assert!(nested.connection.is_none() && nested.work.is_none());
        drop((nested, fresh));

        for changed in ["source", "output", "xmp", "filesystem"] {
            let case = tempfile::tempdir()?;
            let (ctx, source, output) = fixture(case.path())?;
            let xmp = source.with_extension("xmp");
            std::fs::write(&xmp, b"initial XMP content")?;
            let mut marker =
                WorkingCopyMarker::new(ctx.src_dir.clone(), ctx.working_copy.clone(), 1);
            marker.blake3_log = ctx.blake3_log.clone();
            let fresh = Gate1ProofCache::fresh_for_marker(&ctx, &marker)?.unwrap();
            assert!(
                fresh
                    .verify("decode", &source, &output, || match changed {
                        "source" => std::fs::write(&source, b"changed source"),
                        "output" => std::fs::write(&output, b"changed output"),
                        "xmp" => std::fs::write(&xmp, b"changed XMP content"),
                        _ => std::fs::set_times(
                            &output,
                            std::fs::FileTimes::new().set_modified(
                                filetime::FileTime::from_unix_time(1_600_000_000, 0).into()
                            )
                        ),
                    })
                    .is_err(),
                "{changed} changed during a probe"
            );
            assert!(
                fresh.finish().is_err(),
                "{changed} cannot become a final pass"
            );
            assert!(source.exists() && output.exists() && xmp.exists());
        }
        let mut unbound = ctx;
        unbound.blake3_log.get_mut("a.jpeg").unwrap().out_rel = None;
        marker.blake3_log = unbound.blake3_log.clone();
        assert!(Gate1ProofCache::fresh_for_marker(&unbound, &marker).is_err());
        Ok(())
    }

    #[test]
    fn final_input_observations_allow_owned_removals_but_reject_late_xmp_and_media_changes()
    -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut ctx, first_source, first_output) = fixture(temp.path())?;
        let second_source = ctx.src_dir.join("b.jpeg");
        let second_output = ctx.working_copy.join("b.JXL");
        std::fs::write(&second_source, b"second source")?;
        std::fs::write(&second_output, b"second output")?;
        let first_xmp = first_source.with_extension("xmp");
        let second_xmp = second_source.with_extension("xmp");
        std::fs::write(&first_xmp, b"first XMP")?;
        std::fs::write(&second_xmp, b"second XMP")?;
        ctx.blake3_log.insert(
            "b.jpeg".into(),
            Blake3Entry {
                out_rel: Some("b.JXL".into()),
                src: FileProofInput::capture(&second_source)?.blake3,
                out: FileProofInput::capture(&second_output)?.blake3,
                library_asset: None,
            },
        );
        ctx.expected_count = 2;
        let inputs = FinalVerificationInputs::capture(&ctx, &BTreeSet::new())?;
        inputs.verify_unchanged()?;
        assert!(inputs.verify_pair(&first_source, &second_output).is_err());
        assert!(inputs.verify_pair(&first_output, &first_source).is_err());
        assert!(inputs.verify_pair(&first_xmp, &first_output).is_err());
        inputs.verify_pair(&first_source, &first_output)?;
        std::fs::remove_file(&first_source)?;
        std::fs::remove_file(&first_xmp)?;
        inputs.verify_pair(&second_source, &second_output)?;
        std::fs::write(&second_xmp, b"late second XMP")?;
        assert!(inputs.verify_pair(&second_source, &second_output).is_err());
        assert!(second_source.exists() && second_xmp.exists());
        let fresh = FinalVerificationInputs::capture(&ctx, &BTreeSet::from(["a.jpeg".into()]))?;
        fresh.verify_pair(&first_source, &first_output)?;
        assert!(fresh.verify_pair(&first_source, &second_output).is_err());
        std::fs::write(&second_output, b"late output bytes")?;
        assert!(fresh.verify_pair(&second_source, &second_output).is_err());
        assert!(second_source.exists());
        Ok(())
    }

    #[test]
    fn final_pair_rechecks_xmp_selection_on_both_sides_including_resumed_absences() -> io::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let (ctx, source, output) = fixture(temp.path())?;
        let inputs = FinalVerificationInputs::capture(&ctx, &BTreeSet::new())?;
        inputs.verify_unchanged()?;
        for media in [&source, &output] {
            let added = media.with_added_extension("XmP");
            std::fs::write(&added, b"new companion")?;
            assert!(inputs.verify_pair(&source, &output).is_err(), "late XMP");
            std::fs::remove_file(added)?;
            inputs.verify_pair(&source, &output)?;
        }
        let xmp = source.with_extension("XMP");
        std::fs::write(&xmp, b"admitted companion")?;
        let inputs = FinalVerificationInputs::capture(&ctx, &BTreeSet::new())?;
        let competitor = source.with_added_extension("xmp");
        std::fs::write(&competitor, b"second candidate")?;
        assert!(
            inputs.verify_pair(&source, &output).is_err(),
            "ambiguous XMP"
        );
        std::fs::remove_file(competitor)?;
        std::fs::remove_file(&source)?;
        let resumed = FinalVerificationInputs::capture(&ctx, &BTreeSet::from(["a.jpeg".into()]))?;
        resumed.verify_pair(&source, &output)?;
        std::fs::write(&xmp, b"changed after resuming")?;
        assert!(
            resumed.verify_pair(&source, &output).is_err(),
            "resumed XMP"
        );
        assert!(xmp.is_file() && output.is_file());
        std::fs::remove_file(&xmp)?;
        std::fs::remove_dir(&ctx.src_dir)?;
        let pruned = FinalVerificationInputs::capture(&ctx, &BTreeSet::from(["a.jpeg".into()]))?;
        pruned.verify_unchanged()?;
        pruned.verify_pair(&source, &output)?;
        std::fs::create_dir(&ctx.src_dir)?;
        std::fs::write(&xmp, b"new companion in recreated source directory")?;
        assert!(pruned.verify_pair(&source, &output).is_err());
        Ok(())
    }

    #[test]
    fn final_gate_refuses_one_xmp_claimed_by_two_media() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let (mut ctx, source, _) = fixture(temp.path())?;
        let second = source.with_extension("png");
        std::fs::copy(&source, &second)?;
        let shared = source.with_extension("XmP");
        std::fs::write(&shared, b"shared companion")?;
        let mut entry = ctx.blake3_log["a.jpeg"].clone();
        std::fs::copy(
            ctx.working_copy.join("a.JXL"),
            ctx.working_copy.join("second.JXL"),
        )?;
        entry.out_rel = Some("second.JXL".into());
        ctx.blake3_log.insert("a.png".into(), entry);
        ctx.expected_count = 2;
        let err = FinalVerificationInputs::capture(&ctx, &BTreeSet::new()).unwrap_err();
        assert!(err.to_string().contains("XMP is shared"));
        assert!(source.is_file() && second.is_file() && shared.is_file());
        Ok(())
    }

    #[test]
    fn cleanup_rechecks_companions_after_the_journal_is_ready() -> anyhow::Result<()> {
        use crate::fast_img::{
            IntegrityResult, SourceUnlinkEvent, unlink_remaining_xmp, unlink_verified_media,
        };
        let temp = tempfile::tempdir()?;
        let (ctx, source, output) = fixture(temp.path())?;
        let inputs = FinalVerificationInputs::capture(&ctx, &BTreeSet::new())?;
        let proof = IntegrityResult::FinalModernDelivery {
            source_hash: ctx.blake3_log["a.jpeg"].src.clone(),
            output_hash: ctx.blake3_log["a.jpeg"].out.clone(),
        };
        let added = output.with_added_extension("xmp");
        let mut removed = Vec::new();
        let err = unlink_verified_media(
            &source,
            &output,
            &proof,
            &mut removed,
            None,
            Some(&inputs),
            &mut |event, _, _, _| {
                if event == SourceUnlinkEvent::Ready {
                    std::fs::write(&added, b"new output companion")?;
                }
                Ok(())
            },
        )
        .expect_err("new output XMP must protect the source");
        assert!(err.to_string().contains("XMP selection changed"));
        assert!(removed.is_empty() && source.is_file() && added.is_file());

        std::fs::remove_file(&source)?;
        let xmp = source.with_extension("xmp");
        std::fs::write(&xmp, b"admitted companion")?;
        let resumed = FinalVerificationInputs::capture(&ctx, &BTreeSet::from(["a.jpeg".into()]))?;
        let competing = source.with_added_extension("XmP");
        let err = unlink_remaining_xmp(
            &source,
            &output,
            Some(&ctx.blake3_log["a.jpeg"].out),
            &mut removed,
            Some(&resumed),
            &mut |event, _, _, _| {
                if event == SourceUnlinkEvent::Ready {
                    std::fs::write(&competing, b"second candidate")?;
                }
                Ok(())
            },
        )
        .expect_err("ambiguous XMP must be retained on resume");
        assert!(err.to_string().contains("ambiguous XMP"), "{err}");
        assert!(removed.is_empty() && xmp.is_file() && competing.is_file());
        Ok(())
    }

    #[test]
    fn gate1_work_memo_invalidates_changed_bytes_and_xmp_and_never_saves_failure() -> io::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let (mut ctx, source, output) = fixture(temp.path())?;
        let sidecar = source.with_extension("xmp");
        std::fs::write(&sidecar, b"first XMP")?;
        let work = Gate1WorkProofs::default();
        let mut marker = WorkingCopyMarker::new(ctx.src_dir.clone(), ctx.working_copy.clone(), 1);
        marker.blake3_log = ctx.blake3_log.clone();
        let cache = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        cache.verify("decode", &source, &output, || Ok(()))?;
        std::fs::write(&sidecar, b"other XMP")?;
        cache.verify("decode", &source, &output, || Ok(()))?;
        assert_eq!(cache.counts(), (0, 2, 1));
        assert!(
            cache
                .verify("metadata", &source, &output, || Err(error("failed probe")))
                .is_err()
        );
        cache.verify("metadata", &source, &output, || Ok(()))?;
        assert_eq!(cache.counts(), (0, 3, 1));
        assert!(
            cache
                .verify("changed", &source, &output, || {
                    std::fs::write(&sidecar, b"third XMP")
                })
                .is_err()
        );
        cache.finish()?;
        drop(cache);

        std::fs::write(&source, b"different source")?;
        let stale = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        assert!(stale.verify("decode", &source, &output, || Ok(())).is_err());
        drop(stale);
        ctx.blake3_log.get_mut("a.jpeg").unwrap().src = FileProofInput::capture(&source)?.blake3;
        marker.blake3_log = ctx.blake3_log.clone();
        let current = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        current.verify("decode", &source, &output, || Ok(()))?;
        assert_eq!(current.counts(), (0, 1, 1));
        current.finish()?;
        drop(current);

        std::fs::write(&output, b"different output")?;
        ctx.blake3_log.get_mut("a.jpeg").unwrap().out = FileProofInput::capture(&output)?.blake3;
        marker.blake3_log = ctx.blake3_log.clone();
        let changed_output = Gate1ProofCache::for_marker_with_work(&ctx, &marker, &work)?.unwrap();
        changed_output.verify("decode", &source, &output, || Ok(()))?;
        assert_eq!(changed_output.counts(), (0, 1, 1));
        changed_output.finish()?;
        Ok(())
    }

    #[test]
    fn gate1_resume_commits_completed_files_and_never_caches_failure_or_interruption()
    -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let _store =
            mfb_sqlite_store::set_test_store_path_for_tests(temp.path().join("store.sqlite"));
        let (ctx, source, output) = fixture(temp.path())?;
        let cache = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        cache.verify("embedded_metadata", &source, &output, || Ok(()))?;
        let interrupted = cache.verify("decode", &source, &output, || {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "synthetic interruption",
            ))
        });
        assert!(interrupted.is_err());
        drop(cache);
        let resumed = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        resumed.verify("embedded_metadata", &source, &output, || {
            panic!("committed proof must resume")
        })?;
        let called = Cell::new(false);
        resumed.verify("decode", &source, &output, || {
            called.set(true);
            Ok(())
        })?;
        assert!(called.get());
        assert_eq!((resumed.reused.get(), resumed.fresh.get()), (1, 1));
        resumed.finish()?;
        Ok(())
    }

    #[test]
    fn gate1_resume_rehashes_same_size_inputs_and_xmp_and_rejects_mid_probe_changes()
    -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let _store =
            mfb_sqlite_store::set_test_store_path_for_tests(temp.path().join("store.sqlite"));
        let (mut ctx, source, output) = fixture(temp.path())?;
        let xmp = source.with_extension("xmp");
        std::fs::write(&xmp, b"xmp one")?;
        let cache = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        cache.verify("decode", &source, &output, || Ok(()))?;
        drop(cache);
        let modified = std::fs::metadata(&output)?.modified()?;
        std::fs::write(&output, b"synthetic broken")?;
        std::fs::set_times(&output, std::fs::FileTimes::new().set_modified(modified))?;
        let cache = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        assert!(
            cache
                .verify("decode", &source, &output, || panic!(
                    "hash drift must reject before probing"
                ))
                .is_err()
        );
        drop(cache);
        ctx.blake3_log.get_mut("a.jpeg").unwrap().out = FileProofInput::capture(&output)?.blake3;
        let cache = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        cache.verify("decode", &source, &output, || Ok(()))?;
        assert_eq!(cache.invalidated.get(), 1);
        drop(cache);
        std::fs::write(&xmp, b"xmp two")?;
        let cache = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        cache.verify("decode", &source, &output, || Ok(()))?;
        assert_eq!((cache.reused.get(), cache.invalidated.get()), (0, 1));
        assert!(
            cache
                .verify("orientation_reconstruction", &source, &output, || {
                    std::fs::write(&output, b"changed during proof")
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn gate1_resume_authority_binds_worker_tools_contract_and_check_implementation()
    -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let (ctx, _, _) = fixture(temp.path())?;
        let marker = WorkingCopyMarker::new(ctx.src_dir.clone(), ctx.working_copy.clone(), 1);
        let mut contract = FastImgProcessingContract {
            schema: 1,
            size_tolerance_bytes: None,
            tool_policy: crate::runtime_config::ToolPolicy::Fallback,
            fallback_policy: crate::runtime_config::FallbackPolicy::Strict,
            encoding: FastImgEncodingParameters::Jxl {
                pixel_effort_ceiling: None,
                jpeg_effort: 11,
                jpeg_effort_search: crate::runtime_config::JpegEffortSearch::Full,
                archive: false,
                allow_expert_options: false,
            },
        };
        let original = authority_digest(&ctx, &marker, &contract, "tools one", "worker one")?;
        assert_ne!(
            original,
            authority_digest(&ctx, &marker, &contract, "tools two", "worker one")?
        );
        assert_ne!(
            original,
            authority_digest(&ctx, &marker, &contract, "tools one", "worker two")?
        );
        if let FastImgEncodingParameters::Jxl { jpeg_effort, .. } = &mut contract.encoding {
            *jpeg_effort = 10;
        }
        assert_ne!(
            original,
            authority_digest(&ctx, &marker, &contract, "tools one", "worker one")?
        );
        Ok(())
    }

    #[test]
    fn gate1_resume_corruption_and_failed_commit_never_become_pass() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let _store =
            mfb_sqlite_store::set_test_store_path_for_tests(temp.path().join("store.sqlite"));
        let (ctx, source, output) = fixture(temp.path())?;
        let cache = Gate1ProofCache::new(&ctx, Some("authority".into()))?;
        let conn = cache.connection.as_ref().unwrap();
        conn.execute_batch("CREATE TEMP TRIGGER reject_gate_proof BEFORE INSERT ON main.blob_store WHEN NEW.namespace='gate1_verified_file' BEGIN SELECT RAISE(ABORT,'synthetic commit failure'); END;").map_err(error)?;
        assert!(cache.verify("decode", &source, &output, || Ok(())).is_err());
        assert_eq!(cache.fresh.get(), 0);
        conn.execute_batch("DROP TRIGGER reject_gate_proof;")
            .map_err(error)?;
        cache.verify("decode", &source, &output, || Ok(()))?;
        conn.execute(
            "UPDATE blob_store SET payload=?1,payload_blake3=?2 WHERE namespace=?3",
            params![
                b"{".as_slice(),
                blake3::hash(b"{").as_bytes().as_slice(),
                NS_GATE1_PROOF
            ],
        )
        .map_err(error)?;
        let corruption = cache
            .verify("decode", &source, &output, || {
                panic!("corrupt receipt cannot pass")
            })
            .expect_err("corrupt saved proof is a shared persistence failure");
        assert_eq!(corruption.kind(), io::ErrorKind::Other);
        assert_eq!(cache.reused.get(), 0);
        Ok(())
    }

    #[test]
    fn gate1_resume_lifecycle_removes_only_reconstructable_proofs() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let _store =
            mfb_sqlite_store::set_test_store_path_for_tests(temp.path().join("store.sqlite"));
        let state = mfb_sqlite_store::open_store_connection().map_err(error)?;
        mfb_sqlite_store::upsert_blob(
            &state,
            mfb_sqlite_store::NS_CHECKPOINT,
            "state",
            1,
            None,
            b"retain",
            10,
        )
        .map_err(error)?;
        let conn = mfb_sqlite_store::open_cache_store_connection().map_err(error)?;
        for (key, now) in [("old", 1), ("new", 100)] {
            mfb_sqlite_store::upsert_blob(&conn, NS_GATE1_PROOF, key, 1, None, b"proof", now)
                .map_err(error)?;
        }
        maintain_at(
            &conn,
            crate::runtime_config::CachePolicy {
                path_tree_max_bytes: 3,
                path_tree_ttl_seconds: 30,
            },
            100,
        )?;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM blob_store WHERE namespace=?1",
                [NS_GATE1_PROOF],
                |row| row.get(0),
            )
            .map_err(error)?;
        assert_eq!(count, 0);
        assert_eq!(
            mfb_sqlite_store::read_blob(&state, mfb_sqlite_store::NS_CHECKPOINT, "state", 1)
                .map_err(error)?,
            Some(b"retain".to_vec())
        );
        Ok(())
    }
}
