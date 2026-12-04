//! Durable reservation for an identified worker's full JPEG effort search.

use anyhow::Result;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::{fs, io};

#[cfg(any(target_os = "macos", target_os = "linux"))]
const PREFIX: &str = "mfb-jpeg-full-effort-";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const OWNER_FILE: &str = ".mfb-jpeg-owner.json";
#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_OWNER_BYTES: u64 = 2048;
#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_ROOT_ENTRIES: usize = 4096;
#[cfg(any(target_os = "macos", target_os = "linux"))]
const MAX_INSPECTED_DIRECTORIES: usize = 128;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    schema_version: u8,
    role: String,
    run_id: Option<String>,
    invocation_id: String,
    source_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_path_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output_path_blake3: Option<String>,
    directory_name: String,
    device: u64,
    inode: u64,
}

#[derive(Debug, Serialize)]
pub struct JpegScratchObservation {
    schema_version: u8,
    kind: &'static str,
    owner: Owner,
    candidate_count: usize,
    candidate_bytes: u64,
    candidate_integrity: &'static str,
    disposition: &'static str,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn directory_name(directory: &Path) -> Result<&str> {
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid JPEG scratch name")?;
    ensure!(
        name.strip_prefix(PREFIX).is_some_and(valid_id),
        "Invalid JPEG scratch name"
    );
    Ok(name)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_scratch_parent(path: &Path) -> Result<fs::File> {
    use std::os::unix::fs::MetadataExt;

    let parent = crate::io_utils::open_directory_nofollow(path)?;
    let metadata = parent.metadata()?;
    // SAFETY: geteuid takes no arguments and reads the process identity.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.uid() == uid && metadata.mode() & 0o022 == 0,
        "JPEG effort scratch parent must be writable only by its owner"
    );
    Ok(parent)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn open_scratch(directory: &Path) -> Result<(fs::File, fs::File)> {
    use std::os::unix::fs::MetadataExt;

    let expected = crate::process_lock::inspect_mfb_root_path()?
        .canonicalize()?
        .join("tmp");
    ensure!(
        directory.is_absolute() && directory.parent() == Some(expected.as_path()),
        "JPEG effort scratch must be directly inside the formal temporary directory"
    );
    let name = directory_name(directory)?;
    let parent = open_scratch_parent(&expected)?;
    let parent_metadata = parent.metadata()?;
    let uid = parent_metadata.uid();
    let handle = crate::io_utils::open_entry_nofollow(&parent, std::ffi::OsStr::new(name), true)?;
    let metadata = handle.metadata()?;
    ensure!(
        metadata.uid() == uid
            && metadata.mode() & 0o777 == 0o700
            && metadata.dev() == parent_metadata.dev(),
        "JPEG effort scratch directory must be private and on its parent's filesystem"
    );
    Ok((parent, handle))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn reserve(
    directory: &Path,
    source: &Path,
    output: &Path,
    source_blake3: &str,
    run_id: Option<&str>,
    invocation_id: &str,
) -> Result<(Owner, fs::Metadata)> {
    use std::io::Write;
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    };

    ensure!(
        valid_id(invocation_id) && run_id.is_none_or(valid_id),
        "Invalid JPEG scratch worker identity"
    );
    let expected = crate::process_lock::inspect_mfb_root_path()?
        .canonicalize()?
        .join("tmp");
    let observed_parent = directory
        .parent()
        .context("JPEG scratch parent")?
        .canonicalize()?;
    ensure!(
        expected == observed_parent,
        "identified JPEG scratch must use the formal temporary directory"
    );
    let named = expected.join(directory_name(directory)?);
    let (parent, handle) = open_scratch(&named)?;
    let identity = handle.metadata()?;
    let owner = Owner {
        schema_version: 2,
        role: "jpeg_full_effort".into(),
        run_id: run_id.map(str::to_owned),
        invocation_id: invocation_id.to_owned(),
        source_blake3: source_blake3.to_owned(),
        source_path_blake3: Some(
            blake3::hash(source.as_os_str().as_encoded_bytes())
                .to_hex()
                .to_string(),
        ),
        output_path_blake3: Some(
            blake3::hash(output.as_os_str().as_encoded_bytes())
                .to_hex()
                .to_string(),
        ),
        directory_name: directory_name(directory)?.to_owned(),
        device: identity.dev(),
        inode: identity.ino(),
    };
    let payload = serde_json::to_vec(&owner)?;
    ensure!(
        u64::try_from(payload.len())? <= MAX_OWNER_BYTES,
        "JPEG scratch ownership record is too large"
    );
    let name = c".mfb-jpeg-owner.json";
    // SAFETY: the directory handle and fixed NUL-terminated component are live.
    let descriptor = unsafe {
        libc::openat(
            handle.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error()).context("reserve JPEG scratch ownership record");
    }
    // SAFETY: successful openat returns a new owned descriptor.
    let mut record = unsafe { fs::File::from_raw_fd(descriptor) };
    record.write_all(&payload)?;
    record.sync_all()?;
    handle.sync_all()?;
    parent.sync_all()?;
    Ok((owner, record.metadata()?))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn candidate_effort(name: &str) -> Option<u8> {
    let value = name.strip_prefix('e')?.strip_suffix(".jxl")?;
    let effort: u8 = value.parse().ok()?;
    ((1..=11).contains(&effort) && value == effort.to_string()).then_some(effort)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_owner(handle: &fs::File, directory: &Path) -> Result<(Owner, fs::Metadata)> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let before = handle.metadata()?;
    let record =
        crate::io_utils::open_entry_nofollow(handle, std::ffi::OsStr::new(OWNER_FILE), false)?;
    let record_before = record.metadata()?;
    ensure!(
        record_before.is_file()
            && record_before.nlink() == 1
            && record_before.uid() == before.uid()
            && record_before.mode() & 0o777 == 0o600
            && record_before.len() <= MAX_OWNER_BYTES,
        "Invalid JPEG scratch ownership record"
    );
    let mut record = record.take(MAX_OWNER_BYTES + 1);
    let mut bytes = Vec::new();
    record.read_to_end(&mut bytes)?;
    ensure!(
        u64::try_from(bytes.len())? == record_before.len()
            && same_file_metadata(&record_before, &record.get_ref().metadata()?),
        "JPEG scratch ownership record changed during inspection"
    );
    crate::common_utils::validate_unique_json_members(&bytes)?;
    let owner: Owner = serde_json::from_slice(&bytes)?;
    ensure!(
        match owner.schema_version {
            1 => owner.source_path_blake3.is_none() && owner.output_path_blake3.is_none(),
            2 => [&owner.source_path_blake3, &owner.output_path_blake3]
                .into_iter()
                .all(|hash| hash.as_deref().is_some_and(valid_digest)),
            _ => false,
        } && owner.role == "jpeg_full_effort"
            && owner.directory_name == directory_name(directory)?
            && owner.device == before.dev()
            && owner.inode == before.ino()
            && valid_id(&owner.invocation_id)
            && owner.run_id.as_deref().is_none_or(valid_id)
            && valid_digest(&owner.source_blake3),
        "JPEG scratch ownership does not match the observed directory"
    );
    Ok((owner, record_before))
}

// The live process pins the directories. After interruption only the read-only
// inventory may describe a reservation; a new process never inherits this lease.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) struct ActiveSearch {
    path: PathBuf,
    parent: fs::File,
    directory: fs::File,
    owner: Option<(Owner, fs::Metadata)>,
    candidates: std::collections::BTreeMap<PathBuf, fs::Metadata>,
    output: PathBuf,
    original_output: Option<fs::Metadata>,
    source: (PathBuf, fs::Metadata),
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl ActiveSearch {
    pub(super) fn new(
        source: &Path,
        output: &Path,
        reserved_output: Option<&fs::Metadata>,
        hash: &str,
        attempt: Option<&crate::fast_img_store::JpegExecutionAttempt>,
    ) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let source_identity = fs::metadata(source)?;
        let base = output.parent().context("JPEG effort output parent")?;
        let parent = crate::io_utils::open_directory_nofollow(base)?;
        match (fs::symlink_metadata(output), reserved_output) {
            (Ok(current), Some(expected))
                if current.is_file() && same_file_metadata(expected, &current) => {}
            (Err(error), None) if error.kind() == io::ErrorKind::NotFound => {}
            _ => anyhow::bail!("JPEG staging output is occupied, changed, or unavailable"),
        }
        let temp = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(base)?;
        let path = temp.keep();
        let directory = crate::io_utils::open_directory_nofollow(&path)?;
        let owner = attempt
            .map(|worker| {
                reserve(
                    &path,
                    source,
                    output,
                    hash,
                    worker.run_id.as_deref(),
                    &worker.invocation_id,
                )
            })
            .transpose()?;
        let lease = Self {
            path,
            parent,
            directory,
            owner,
            candidates: std::collections::BTreeMap::new(),
            source: (source.to_path_buf(), source_identity),
            output: output.to_path_buf(),
            original_output: reserved_output.cloned(),
        };
        lease.recheck()?;
        Ok(lease)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    fn recheck(&self) -> Result<()> {
        let parent = crate::io_utils::open_directory_nofollow(
            self.path.parent().context("JPEG scratch parent")?,
        )?;
        crate::io_utils::check_open_file_identity(&self.parent.metadata()?, &parent.metadata()?)?;
        let current = crate::io_utils::open_entry_nofollow(
            &parent,
            self.path.file_name().context("JPEG scratch name")?,
            true,
        )?;
        crate::io_utils::check_open_file_identity(
            &self.directory.metadata()?,
            &current.metadata()?,
        )?;
        if let Some((expected, original)) = &self.owner {
            let (observed, metadata) = read_owner(&current, &self.path)?;
            ensure!(
                observed == *expected && same_file_metadata(original, &metadata),
                "JPEG scratch ownership record changed since reservation"
            );
        }
        Ok(())
    }

    fn inspect_entries(&self) -> Result<()> {
        self.recheck()?;
        let handle = crate::io_utils::open_directory_nofollow(&self.path)?;
        let mut listing = DirectoryEntries::open(&handle)?;
        let mut listed = 0;
        while let Some((name, _)) = listing.next()? {
            listed += 1;
            if name == OWNER_FILE && self.owner.is_some() {
                continue;
            }
            let path = self.path.join(name);
            let prior = self
                .candidates
                .get(&path)
                .context("unowned entry in JPEG scratch")?;
            let observed =
                crate::io_utils::open_entry_nofollow(&self.directory, name, false)?.metadata()?;
            ensure!(
                same_file_metadata(prior, &observed),
                "JPEG scratch candidate changed after encoding"
            );
        }
        ensure!(
            listed == self.candidates.len() + usize::from(self.owner.is_some()),
            "JPEG scratch contents changed during the search"
        );
        Ok(())
    }

    pub(super) fn prepare(&self, effort: u8) -> Result<PathBuf> {
        self.inspect_entries()?;
        let path = self.path.join(format!("e{effort}.jxl"));
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
            _ => anyhow::bail!("JPEG candidate path is already occupied or cannot be inspected"),
        }
    }

    pub(super) fn observe(&mut self, path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        self.recheck()?;
        let name = path.file_name().context("missing JPEG candidate name")?;
        let file = match crate::io_utils::open_entry_nofollow(&self.directory, name, false) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        let metadata = file.metadata()?;
        let directory = self.directory.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.dev() == directory.dev()
                && metadata.nlink() == 1
                && metadata.uid() == directory.uid(),
            "unowned JPEG effort candidate"
        );
        self.candidates.insert(path.to_path_buf(), metadata);
        Ok(())
    }

    fn check_candidate(&self, path: &Path) -> Result<()> {
        self.recheck()?;
        let expected = self
            .candidates
            .get(path)
            .context("unrecorded JPEG candidate")?;
        let named = crate::io_utils::open_entry_nofollow(
            &self.directory,
            path.file_name().context("JPEG candidate name")?,
            false,
        )?;
        ensure!(
            same_file_metadata(expected, &named.metadata()?),
            "JPEG effort candidate was replaced"
        );
        Ok(())
    }

    pub(super) fn remove(&mut self, path: &Path) -> Result<()> {
        self.check_candidate(path)?;
        unlink_entry(&self.directory, path, false)?;
        self.candidates.remove(path);
        Ok(())
    }

    pub(super) fn publish(&mut self, path: &Path) -> Result<()> {
        use std::os::fd::AsRawFd;
        self.inspect_entries()?;
        self.check_candidate(path)?;
        ensure!(
            same_file_metadata(&self.source.1, &fs::metadata(&self.source.0)?),
            "JPEG source identity changed before candidate selection"
        );
        let source = component(path)?;
        let dest = component(&self.output)?;
        if let Some(prior) = &self.original_output {
            let observed = crate::io_utils::open_entry_nofollow(
                &self.parent,
                self.output.file_name().context("JPEG output name")?,
                false,
            )?;
            ensure!(
                same_file_metadata(prior, &observed.metadata()?),
                "JPEG staging output changed during search"
            );
            // SAFETY: both directories are pinned and both names are single components.
            if unsafe {
                libc::renameat(
                    self.directory.as_raw_fd(),
                    source.as_ptr(),
                    self.parent.as_raw_fd(),
                    dest.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error().into());
            }
        } else {
            // linkat publishes with no replacement when the output was absent at admission.
            if unsafe {
                libc::linkat(
                    self.directory.as_raw_fd(),
                    source.as_ptr(),
                    self.parent.as_raw_fd(),
                    dest.as_ptr(),
                    0,
                )
            } != 0
            {
                return Err(io::Error::last_os_error().into());
            }
            unlink_entry(&self.directory, path, false)?;
        }
        self.candidates.remove(path);
        Ok(())
    }

    pub(super) fn close(mut self) -> Result<()> {
        self.inspect_entries()?;
        while let Some(path) = self.candidates.keys().next().cloned() {
            self.remove(&path)?;
        }
        self.recheck()?;
        if self.owner.is_some() {
            unlink_entry(&self.directory, Path::new(OWNER_FILE), false)?;
        }
        // Removing an empty directory fails if an unknown entry arrived during cleanup.
        unlink_entry(&self.parent, &self.path, true)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn component(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::CString::new(
        path.file_name()
            .context("missing JPEG scratch component")?
            .as_bytes(),
    )?)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn unlink_entry(parent: &fs::File, path: &Path, directory: bool) -> Result<()> {
    use std::os::fd::AsRawFd;
    let name = component(path)?;
    // SAFETY: unlinkat receives an open directory and a single NUL-terminated component.
    if unsafe {
        libc::unlinkat(
            parent.as_raw_fd(),
            name.as_ptr(),
            if directory { libc::AT_REMOVEDIR } else { 0 },
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

// Portable fallback: an encoder error or an unwind can leave unverified entries behind.
// Only the OS may decide that the directory is empty, including during unwinding.
#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
struct EmptyOnlyScratch {
    path: PathBuf,
    cleanup_attempted: bool,
}

#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
impl EmptyOnlyScratch {
    fn new(parent: &Path) -> std::io::Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("mfb-jpeg-full-effort-")
            .tempdir_in(parent)?;
        Ok(Self {
            path: directory.keep(),
            cleanup_attempted: false,
        })
    }

    fn close(mut self) -> std::io::Result<()> {
        self.cleanup_attempted = true;
        std::fs::remove_dir(&self.path)
    }
}

#[cfg(any(test, not(any(target_os = "macos", target_os = "linux"))))]
impl Drop for EmptyOnlyScratch {
    fn drop(&mut self) {
        if !self.cleanup_attempted
            && let Err(error) = std::fs::remove_dir(&self.path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(kind = ?error.kind(), "JPEG search scratch retained after interruption");
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) struct ActiveSearch {
    temp: EmptyOnlyScratch,
    output: PathBuf,
    replace: bool,
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl ActiveSearch {
    pub(super) fn new(
        _: &Path,
        output: &Path,
        prior: Option<&std::fs::Metadata>,
        _: &str,
        _: Option<&crate::fast_img_store::JpegExecutionAttempt>,
    ) -> Result<Self> {
        use anyhow::Context;
        Ok(Self {
            temp: EmptyOnlyScratch::new(output.parent().context("JPEG effort output parent")?)?,
            output: output.into(),
            replace: prior.is_some(),
        })
    }
    pub(super) fn path(&self) -> &Path {
        &self.temp.path
    }
    pub(super) fn prepare(&self, effort: u8) -> Result<PathBuf> {
        Ok(self.path().join(format!("e{effort}.jxl")))
    }
    pub(super) fn observe(&mut self, _: &Path) -> Result<()> {
        Ok(())
    }
    pub(super) fn remove(&mut self, path: &Path) -> Result<()> {
        Ok(std::fs::remove_file(path)?)
    }
    pub(super) fn publish(&mut self, path: &Path) -> Result<()> {
        if self.replace {
            std::fs::rename(path, &self.output)?;
        } else {
            std::fs::hard_link(path, &self.output)?;
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
    pub(super) fn close(self) -> Result<()> {
        Ok(self.temp.close()?)
    }
}

#[cfg(test)]
#[test]
fn portable_jpeg_scratch_removes_only_empty_directories() -> Result<()> {
    let parent = tempfile::tempdir()?;
    for explicit_close in [false, true] {
        for foreign_entry in [false, true] {
            let directory = EmptyOnlyScratch::new(parent.path())?;
            let path = directory.path.clone();
            let entry = path.join("e9.jxl");
            if foreign_entry {
                std::fs::write(&entry, b"foreign")?;
            }
            if explicit_close {
                assert_eq!(directory.close().is_err(), foreign_entry);
            } else {
                drop(directory);
            }
            assert_eq!(path.try_exists()?, foreign_entry);
            if foreign_entry {
                assert_eq!(std::fs::read(entry)?, b"foreign");
            }
        }
    }
    Ok(())
}

/// Inspect an exact existing scratch reservation without claiming candidate integrity.
/// # Errors
/// Rejects unavailable/foreign paths, malformed evidence and unexpected entries.
pub fn inspect_jpeg_effort_scratch(directory: &Path) -> Result<JpegScratchObservation> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::ffi::OsStr;
        use std::os::unix::fs::MetadataExt;

        let (_, handle) = open_scratch(directory)?;
        let before = handle.metadata()?;
        let (owner, record_before) = read_owner(&handle, directory)?;
        let mut candidate_count = 0;
        let mut candidate_bytes = 0_u64;
        for effort in 1..=11 {
            let name = format!("e{effort}.jxl");
            let candidate =
                match crate::io_utils::open_entry_nofollow(&handle, OsStr::new(&name), false) {
                    Ok(candidate) => candidate,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(error).context("JPEG scratch candidate inspection failed");
                    }
                };
            let metadata = candidate.metadata()?;
            ensure!(
                candidate_count < 2
                    && metadata.is_file()
                    && metadata.nlink() == 1
                    && metadata.dev() == before.dev()
                    && metadata.uid() == before.uid(),
                "JPEG scratch candidate has unexpected filesystem identity"
            );
            candidate_count += 1;
            candidate_bytes = candidate_bytes
                .checked_add(metadata.len())
                .context("JPEG scratch byte count overflow")?;
        }
        let mut entries = DirectoryEntries::open(&handle)?;
        let mut listed = 0;
        while let Some((name, _)) = entries.next()? {
            ensure!(
                listed < 3
                    && (name == OWNER_FILE || name.to_str().and_then(candidate_effort).is_some()),
                "JPEG scratch has unexpected entries"
            );
            listed += 1;
        }
        ensure!(
            listed == candidate_count + 1,
            "JPEG scratch changed or has unexpected entries"
        );
        let (_, current) = open_scratch(directory)?;
        ensure!(
            same_file_metadata(&before, &current.metadata()?),
            "JPEG scratch directory changed during inspection"
        );
        let current_record = crate::io_utils::open_entry_nofollow(
            &current,
            std::ffi::OsStr::new(OWNER_FILE),
            false,
        )?;
        ensure!(
            same_file_metadata(&record_before, &current_record.metadata()?),
            "JPEG scratch ownership record was replaced during inspection"
        );
        Ok(JpegScratchObservation {
            schema_version: 1,
            kind: "fast_img_jpeg_scratch",
            owner,
            candidate_count,
            candidate_bytes,
            candidate_integrity: "unverified",
            disposition: "recovery_protected",
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = directory;
        anyhow::bail!("JPEG scratch ownership inspection is unavailable on this platform")
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn same_file_metadata(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.len() == right.len()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
        && left.ctime() == right.ctime()
        && left.ctime_nsec() == right.ctime_nsec()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
struct DirectoryEntries(*mut libc::DIR);

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl DirectoryEntries {
    fn open(handle: &fs::File) -> Result<Self> {
        use std::os::fd::{AsRawFd, IntoRawFd};

        let listing = handle.try_clone()?;
        // SAFETY: listing supplies a live, owned directory descriptor.
        let stream = unsafe { libc::fdopendir(listing.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error()).context("open JPEG scratch directory stream");
        }
        let _ = listing.into_raw_fd();
        Ok(Self(stream))
    }

    fn next(&mut self) -> Result<Option<(&std::ffi::OsStr, u8)>> {
        use std::ffi::{CStr, OsStr};
        use std::os::unix::ffi::OsStrExt;

        loop {
            #[cfg(target_os = "macos")]
            let errno = unsafe { libc::__error() };
            #[cfg(target_os = "linux")]
            let errno = unsafe { libc::__errno_location() };
            // SAFETY: errno is thread-local and this object owns the live stream.
            let entry = unsafe {
                *errno = 0;
                libc::readdir(self.0)
            };
            if entry.is_null() {
                if unsafe { *errno } != 0 {
                    return Err(io::Error::last_os_error()).context("enumerate JPEG scratch");
                }
                return Ok(None);
            }
            // SAFETY: the name is live and NUL-terminated until the next mutable access.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if !matches!(name, b"." | b"..") {
                return Ok(Some((OsStr::from_bytes(name), unsafe { (*entry).d_type })));
            }
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Drop for DirectoryEntries {
    fn drop(&mut self) {
        // SAFETY: successful fdopendir transferred sole descriptor ownership to us.
        unsafe { libc::closedir(self.0) };
    }
}

#[derive(Debug, Serialize)]
pub struct JpegScratchInventory {
    schema_version: u8,
    kind: &'static str,
    root_state: &'static str,
    examined_entries: usize,
    recovery_protected: usize,
    unknown_reservations: usize,
    excluded_entries: usize,
    publication_directories: usize,
    publication_other_entries: usize,
    #[serde(skip)]
    publication_unresolved_type: bool,
    #[serde(skip)]
    publication_roots: Vec<(PathBuf, std::fs::Metadata)>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[serde(skip)]
    publication_parent: (PathBuf, Option<fs::Metadata>),
    enumeration_limited: bool,
    validation_limited: bool,
    candidate_bytes_observed: u64,
    reservations: Vec<JpegScratchObservation>,
}

impl JpegScratchInventory {
    /// Bounded, same-volume directory identities for a subsequent read-only size check.
    /// These process-local paths are never serialized in the inventory.
    #[must_use]
    pub fn publication_roots(&self) -> &[(PathBuf, std::fs::Metadata)] {
        &self.publication_roots
    }

    /// Check whether the enumerated set may have changed during the size check.
    /// A replaced or unreadable parent no longer identifies the observed temporary root.
    pub fn publication_listing_is_current(&self) -> Result<bool> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let (path, expected) = &self.publication_parent;
            let Some(expected) = expected else {
                return match fs::symlink_metadata(path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
                    Err(error) => Err(error.into()),
                    Ok(_) => Ok(false),
                };
            };
            let current = open_scratch_parent(path)?.metadata()?;
            crate::io_utils::check_open_file_identity(expected, &current)?;
            Ok(same_file_metadata(expected, &current))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        anyhow::bail!("JPEG scratch inventory is unavailable on this platform")
    }

    #[must_use]
    pub const fn all_publication_roots_measured(&self, measured: usize) -> bool {
        !self.enumeration_limited
            && !self.publication_unresolved_type
            && self.publication_directories == measured
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl JpegScratchInventory {
    const fn empty(root: PathBuf) -> Self {
        Self {
            schema_version: 1,
            kind: "fast_img_jpeg_scratch_list",
            root_state: "absent",
            examined_entries: 0,
            recovery_protected: 0,
            unknown_reservations: 0,
            excluded_entries: 0,
            publication_directories: 0,
            publication_other_entries: 0,
            publication_unresolved_type: false,
            publication_roots: Vec::new(),
            publication_parent: (root, None),
            enumeration_limited: false,
            validation_limited: false,
            candidate_bytes_observed: 0,
            reservations: Vec::new(),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn observed_scratch_inventory(
    root: &Path,
    parent: &fs::File,
    max_entries: usize,
    max_directories: usize,
) -> Result<JpegScratchInventory> {
    let mut report = JpegScratchInventory::empty(root.to_owned());
    report.root_state = "observed";
    let before = parent.metadata()?;
    let mut matching = Vec::<PathBuf>::new();
    let mut entries = DirectoryEntries::open(parent)?;
    while let Some((name, kind)) = entries.next()? {
        if report.examined_entries == max_entries {
            report.enumeration_limited = true;
            break;
        }
        report.examined_entries += 1;
        if name.as_encoded_bytes().starts_with(PREFIX.as_bytes()) {
            if matching.len() == max_directories {
                report.validation_limited = true;
                report.unknown_reservations += 1;
            } else {
                matching.push(root.join(name));
            }
        } else {
            report.excluded_entries += 1;
            if name
                .to_str()
                .is_some_and(crate::fast_img_store::PendingPublication::matches_stage_name)
            {
                // Keep identities only for the bounded read-only follow-up. No path grants ownership.
                use std::os::unix::fs::MetadataExt;
                if kind == libc::DT_DIR {
                    report.publication_directories += 1;
                    if report.publication_directories <= max_directories
                        && let Ok(metadata) =
                            crate::io_utils::open_entry_nofollow(parent, name, true)
                                .and_then(|directory| directory.metadata())
                        && metadata.dev() == before.dev()
                    {
                        report.publication_roots.push((root.join(name), metadata));
                    }
                } else {
                    report.publication_other_entries += 1;
                    report.publication_unresolved_type |= kind == libc::DT_UNKNOWN;
                }
            }
        }
    }

    report
        .publication_roots
        .sort_unstable_by(|a, b| a.0.cmp(&b.0));
    matching.sort_unstable();
    for path in matching {
        match inspect_jpeg_effort_scratch(&path) {
            Ok(observation) => {
                report.candidate_bytes_observed = report
                    .candidate_bytes_observed
                    .checked_add(observation.candidate_bytes)
                    .context("JPEG scratch inventory byte count overflow")?;
                report.reservations.push(observation);
                report.recovery_protected += 1;
            }
            Err(_) => report.unknown_reservations += 1,
        }
    }
    let current = open_scratch_parent(root)?;
    ensure!(
        same_file_metadata(&before, &current.metadata()?),
        "JPEG scratch root changed during inspection"
    );
    report.publication_parent.1 = Some(before);
    Ok(report)
}

/// List bounded reservations in the configured formal temporary directory.
///
/// Only examined entries contribute to counts. Limit flags identify partial observations.
/// Unknown matching names have no recognized ownership and are never included in the bytes.
/// # Errors
/// Rejects unsupported platforms, unsafe roots, and directory changes during inspection.
pub fn list_jpeg_effort_scratch() -> Result<JpegScratchInventory> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let configured = crate::process_lock::inspect_mfb_root_path()?;
        let root = match configured.canonicalize() {
            Ok(root) => root.join("tmp"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(JpegScratchInventory::empty(configured.join("tmp")));
            }
            Err(error) => return Err(error).context("resolve formal JPEG scratch root"),
        };
        let parent = match open_scratch_parent(&root) {
            Ok(parent) => parent,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                return Ok(JpegScratchInventory::empty(root));
            }
            Err(error) => return Err(error).context("open formal JPEG scratch root"),
        };
        observed_scratch_inventory(&root, &parent, MAX_ROOT_ENTRIES, MAX_INSPECTED_DIRECTORIES)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("JPEG scratch inventory is unavailable on this platform")
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::fast_img_store::JpegExecutionAttempt;

    #[test]
    fn jpeg_scratch_reservation_precedes_encoder_and_rejects_foreign_directory() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let state = root.join("state");
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            state.to_str().context("synthetic state")?,
        );
        let scratch_root = crate::process_lock::get_mfb_tmp_dir()?;
        let source = root.join("private-name.jpg");
        fs::write(&source, b"synthetic")?;
        let output = scratch_root.join("output.jxl");
        let attempt = JpegExecutionAttempt {
            run_id: Some("synthetic-run".into()),
            invocation_id: "synthetic-invocation".into(),
        };
        let mut first = true;
        let mut directory = None;
        super::super::run_jpeg_full_effort_search_for_worker(
            &source,
            &output,
            Some(&attempt),
            |effort, candidate| {
                let path = candidate.parent().context("candidate parent")?;
                if first {
                    first = false;
                    directory = Some(path.to_path_buf());
                    let before = fs::read(path.join(OWNER_FILE))?;
                    let inventory = inspect_jpeg_effort_scratch(path)?;
                    assert_eq!(inventory.owner.run_id.as_deref(), Some("synthetic-run"));
                    assert_eq!(inventory.owner.invocation_id, "synthetic-invocation");
                    assert_eq!(inventory.candidate_count, 0);
                    assert_eq!(inventory.candidate_integrity, "unverified");
                    assert_eq!(inventory.disposition, "recovery_protected");
                    assert!(!String::from_utf8_lossy(&before).contains("private-name"));
                    assert_eq!(fs::read(path.join(OWNER_FILE))?, before);
                }
                fs::write(candidate, vec![effort; usize::from(effort)])?;
                let inventory = inspect_jpeg_effort_scratch(path)?;
                assert!((1..=2).contains(&inventory.candidate_count));
                Ok(())
            },
            |()| true,
            |_| Ok(()),
        )?;
        assert!(!directory.context("missing observed scratch")?.exists());
        assert_eq!(fs::read(&output)?, [1]);

        let owned = tempfile::Builder::new()
            .prefix(PREFIX)
            .tempdir_in(&scratch_root)?;
        let foreign = tempfile::Builder::new()
            .prefix(PREFIX)
            .tempdir_in(&scratch_root)?;
        for path in [owned.path(), foreign.path()] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        reserve(
            owned.path(),
            &source,
            &output,
            &"a".repeat(64),
            None,
            "synthetic-invocation",
        )?;
        // Old reservations remain strictly read-only inventory even without path bindings.
        let mut legacy: serde_json::Value =
            serde_json::from_slice(&fs::read(owned.path().join(OWNER_FILE))?)?;
        let fields = legacy.as_object_mut().context("synthetic owner fields")?;
        fields.remove("source_path_blake3");
        fields.remove("output_path_blake3");
        fs::write(owned.path().join(OWNER_FILE), serde_json::to_vec(fields)?)?;
        assert!(inspect_jpeg_effort_scratch(owned.path()).is_err());
        fields.insert("schema_version".into(), 1.into());
        fs::write(owned.path().join(OWNER_FILE), serde_json::to_vec(fields)?)?;
        let observation = inspect_jpeg_effort_scratch(owned.path())?;
        assert_eq!(observation.owner.schema_version, 1);
        assert_eq!(observation.disposition, "recovery_protected");
        fs::copy(
            owned.path().join(OWNER_FILE),
            foreign.path().join(OWNER_FILE),
        )?;
        assert!(inspect_jpeg_effort_scratch(foreign.path()).is_err());
        fs::write(owned.path().join("unowned"), b"leave untouched")?;
        assert!(inspect_jpeg_effort_scratch(owned.path()).is_err());
        assert_eq!(fs::read(owned.path().join("unowned"))?, b"leave untouched");
        fs::remove_file(owned.path().join("unowned"))?;
        std::os::unix::fs::symlink(&source, owned.path().join("e1.jxl"))?;
        assert!(inspect_jpeg_effort_scratch(owned.path()).is_err());
        assert_eq!(fs::read(&source)?, b"synthetic");
        Ok(())
    }

    #[test]
    fn jpeg_search_keeps_unowned_or_replaced_entries_and_destination() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.path().to_str().context("test state")?,
        );
        let tmp = crate::process_lock::get_mfb_tmp_dir()?;
        let input = root.path().join("source.jpg");
        fs::write(&input, b"synthetic JPEG")?;
        let attempt = JpegExecutionAttempt {
            run_id: Some("one-run".into()),
            invocation_id: "one-worker".into(),
        };
        for cause in [
            "directory",
            "unknown",
            "candidate",
            "run_id",
            "invocation_id",
            "source_blake3",
            "source_path_blake3",
            "output_path_blake3",
            "owner_copy",
            "source_replacement",
            "late_output",
            "replaced_output",
        ] {
            let output = tmp.join(cause);
            if cause != "late_output" {
                fs::write(&output, b"prior destination")?;
            }
            let mut evidence = None;
            let result = super::super::run_jpeg_full_effort_search_for_worker(
                &input,
                &output,
                Some(&attempt),
                |effort, candidate| {
                    let directory = candidate.parent().context("scratch")?;
                    let receipt = directory.join(OWNER_FILE);
                    if effort == 1 {
                        let entry = match cause {
                            "directory" => {
                                fs::rename(directory, tmp.join("detached"))?;
                                fs::create_dir(directory)?;
                                directory.join("leave.txt")
                            }
                            "unknown" => directory.join("untracked.txt"),
                            "candidate" => {
                                let best = directory.join("e9.jxl");
                                fs::rename(&best, tmp.join("detached-candidate"))?;
                                best
                            }
                            "source_replacement" => {
                                let original = fs::read(&input)?;
                                fs::rename(&input, tmp.join("original-input"))?;
                                fs::write(&input, original)?;
                                input.clone()
                            }
                            "late_output" | "replaced_output" => {
                                if output.exists() {
                                    fs::rename(&output, tmp.join("prior-output"))?;
                                }
                                output.clone()
                            }
                            "owner_copy" => {
                                let copy = directory.join("copy");
                                fs::copy(&receipt, &copy)?;
                                fs::rename(copy, &receipt)?;
                                receipt.clone()
                            }
                            field => {
                                let mut owner: serde_json::Value =
                                    serde_json::from_slice(&fs::read(&receipt)?)?;
                                owner[field] = if field.ends_with("blake3") {
                                    "a".repeat(64)
                                } else {
                                    "other".into()
                                }
                                .into();
                                fs::write(&receipt, serde_json::to_vec(&owner)?)?;
                                receipt.clone()
                            }
                        };
                        if entry != receipt && entry != input {
                            fs::write(&entry, b"unrelated")?;
                        }
                        evidence = Some((entry.clone(), fs::read(entry)?));
                    }
                    fs::write(candidate, vec![effort; usize::from(effort)])?;
                    Ok(())
                },
                |()| true,
                |_| Ok(()),
            );
            assert!(result.is_err(), "{cause} was trusted");
            let (entry, bytes) = evidence.context("missing test observation")?;
            assert_eq!(
                fs::read(entry)?,
                bytes,
                "foreign entry removed or changed: {cause}"
            );
            if !cause.ends_with("output") {
                assert_eq!(fs::read(&output)?, b"prior destination");
            }
        }
        Ok(())
    }

    #[test]
    fn failed_encoder_does_not_claim_the_current_candidate_name() -> Result<()> {
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let state = tempfile::tempdir()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            state.path().to_str().context("state")?,
        );
        let tmp = crate::process_lock::get_mfb_tmp_dir()?;
        let input = state.path().join("source.jpg");
        fs::write(&input, b"synthetic input")?;
        let output = tmp.join("staged");
        for launch_error in [false, true] {
            let mut unexpected = None;
            let result = super::super::run_jpeg_full_effort_search_for_worker(
                &input,
                &output,
                Some(&JpegExecutionAttempt {
                    run_id: Some("test-run".into()),
                    invocation_id: "test-invocation".into(),
                }),
                |effort, candidate| {
                    if effort == 1 {
                        fs::write(candidate, b"independent same-name file")?;
                        unexpected = Some(candidate.to_path_buf());
                        if launch_error {
                            anyhow::bail!("encoder did not produce a receipt");
                        }
                        return Ok(false);
                    }
                    fs::write(candidate, b"first candidate")?;
                    Ok(true)
                },
                |ok| *ok,
                |_| Ok(()),
            );
            assert!(result.is_err());
            let candidate = unexpected.context("missing test observation")?;
            assert_eq!(fs::read(&candidate)?, b"independent same-name file");
            let observed =
                inspect_jpeg_effort_scratch(&candidate.parent().unwrap().canonicalize()?)?;
            assert_eq!(observed.candidate_count, 2);
            assert_eq!(observed.candidate_integrity, "unverified");
            assert!(!output.exists());
        }
        Ok(())
    }

    #[test]
    fn interrupted_jpeg_search_receipt_is_inspectable_but_not_reused() -> Result<()> {
        const CHILD: &str = "PEMIA_TEST_INTERRUPT_JPEG_SEARCH";
        if let Some(path) = std::env::var_os(CHILD) {
            let root = PathBuf::from(path);
            let tmp = crate::process_lock::get_mfb_tmp_dir()?;
            return super::super::run_jpeg_full_effort_search_for_worker(
                &root.join("source"),
                &tmp.join("output"),
                Some(&JpegExecutionAttempt {
                    run_id: Some("interrupted-run".into()),
                    invocation_id: "interrupted-worker".into(),
                }),
                |_, candidate| -> Result<()> {
                    fs::write(candidate, b"partial encode")?;
                    std::process::exit(43)
                },
                |()| true,
                |_| Ok(()),
            )
            .map(|_| ());
        }
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            root.path().to_str().context("test state")?,
        );
        let input = root.path().join("source");
        fs::write(&input, b"JPEG input")?;
        let test = std::thread::current()
            .name()
            .context("test name")?
            .to_owned();
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &test])
            .env(CHILD, root.path())
            .status()?;
        assert_eq!(status.code(), Some(43));
        let tmp = crate::process_lock::get_mfb_tmp_dir()?;
        let orphan = fs::read_dir(&tmp)?
            .next()
            .context("scratch missing")??
            .path();
        let seen = inspect_jpeg_effort_scratch(&orphan.canonicalize()?)?;
        assert_eq!(seen.candidate_integrity, "unverified");
        assert_eq!(seen.disposition, "recovery_protected");
        assert_eq!(seen.owner.run_id.as_deref(), Some("interrupted-run"));
        assert!(seen.owner.output_path_blake3.is_some());
        let receipt = fs::read(orphan.join(OWNER_FILE))?;
        let mut attempts = 0;
        super::super::run_jpeg_full_effort_search_for_worker(
            &input,
            &tmp.join("output"),
            Some(&JpegExecutionAttempt {
                run_id: Some("new-run".into()),
                invocation_id: "new-worker".into(),
            }),
            |effort, candidate| {
                attempts += 1;
                assert_ne!(candidate.parent(), Some(orphan.as_path()));
                fs::write(candidate, vec![effort; usize::from(effort)])?;
                Ok(())
            },
            |()| true,
            |_| Ok(()),
        )?;
        assert_eq!(attempts, 11);
        assert_eq!(fs::read(tmp.join("output"))?, [1]);
        assert_eq!(fs::read(orphan.join("e9.jxl"))?, b"partial encode");
        assert_eq!(fs::read(orphan.join(OWNER_FILE))?, receipt);
        Ok(())
    }

    #[test]
    fn jpeg_scratch_inventory_is_bounded_read_only_and_rejects_unowned_entries() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        if crate::common_utils::isolated_test_process() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let state = root.join("state");
        let _state = crate::common_utils::EnvGuard::set(
            crate::constants::ENV_MFB_HOME_ROOT,
            state.to_str().context("synthetic state")?,
        );
        assert_eq!(list_jpeg_effort_scratch()?.root_state, "absent");
        assert!(!state.exists());
        let scratch = crate::process_lock::get_mfb_tmp_dir()?;
        let owned = scratch.join(format!("{PREFIX}z-good"));
        let other_owned = scratch.join(format!("{PREFIX}a-good"));
        let foreign = scratch.join(format!("{PREFIX}copied"));
        for dir in [&owned, &other_owned, &foreign] {
            fs::create_dir(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        reserve(
            &owned,
            &root.join("source"),
            &root.join("output"),
            &"a".repeat(64),
            Some("synthetic-run"),
            "synthetic-invocation",
        )?;
        reserve(
            &other_owned,
            &root.join("source-b"),
            &root.join("output-b"),
            &"b".repeat(64),
            None,
            "synthetic-other",
        )?;
        fs::copy(owned.join(OWNER_FILE), foreign.join(OWNER_FILE))?;
        fs::write(owned.join("e9.jxl"), b"synthetic")?;
        fs::write(scratch.join("unrelated.txt"), b"untouched")?;
        symlink(&owned, scratch.join(format!("{PREFIX}link")))?;
        let publication = scratch.join(".mfb-fast-img-publish-synthetic");
        fs::create_dir(&publication)?;
        fs::write(publication.join("foreign-note"), b"private")?;
        symlink(&publication, scratch.join(".mfb-fast-img-publish-link"))?;
        fs::write(scratch.join(".mfb-fast-img-publish-regular"), b"outside")?;
        fs::create_dir(scratch.join(".mfb-fast-img-publish-"))?;
        let before = fs::metadata(&scratch)?;
        let owner_before = fs::read(owned.join(OWNER_FILE))?;

        let report = list_jpeg_effort_scratch()?;
        assert_eq!(report.root_state, "observed");
        assert_eq!(
            (
                report.examined_entries,
                report.recovery_protected,
                report.unknown_reservations,
                report.excluded_entries,
                report.candidate_bytes_observed
            ),
            (9, 2, 2, 5, 9)
        );
        assert_eq!(
            report
                .reservations
                .iter()
                .map(|item| item.owner.directory_name.as_str())
                .collect::<Vec<_>>(),
            [
                other_owned.file_name().unwrap().to_str().unwrap(),
                owned.file_name().unwrap().to_str().unwrap()
            ]
        );
        assert!(
            report
                .reservations
                .iter()
                .all(|item| item.candidate_integrity == "unverified"
                    && item.disposition == "recovery_protected")
        );
        assert_eq!(
            (
                report.publication_directories,
                report.publication_other_entries
            ),
            (1, 2)
        );
        assert!(!report.enumeration_limited && !report.validation_limited);
        assert_eq!(fs::read(publication.join("foreign-note"))?, b"private");

        let parent = open_scratch_parent(&scratch)?;
        let limited = observed_scratch_inventory(&scratch, &parent, 4, 0)?;
        assert!(limited.enumeration_limited);
        assert_eq!(limited.validation_limited, limited.unknown_reservations > 0);
        assert!(
            limited.publication_directories + limited.publication_other_entries
                <= limited.excluded_entries
        );
        assert_eq!(limited.examined_entries, 4);
        assert_eq!(limited.unknown_reservations + limited.excluded_entries, 4);
        assert!(limited.reservations.is_empty());
        assert!(same_file_metadata(&before, &fs::metadata(&scratch)?));
        assert_eq!(fs::read(owned.join(OWNER_FILE))?, owner_before);
        assert_eq!(fs::read(scratch.join("unrelated.txt"))?, b"untouched");

        let moved = state.join("held-tmp");
        fs::rename(&scratch, &moved)?;
        symlink(&moved, &scratch)?;
        assert!(list_jpeg_effort_scratch().is_err());
        Ok(())
    }
}
