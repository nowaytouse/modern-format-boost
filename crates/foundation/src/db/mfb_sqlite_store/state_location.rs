//! One-way, recoverable relocation of the formal Core SQLite store.

use super::{STORE_FILE_NAME, StoreFileIdentity, StorePathBinding, schema_version};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

const PENDING: &str = ".core-state-relocation-pending.json";
const ACTIVE: &str = ".core-state-relocation-active.json";
const BACKUPS: &str = "relocation-backups";
const BACKUP: &str = "mfb_store.sqlite";
const CANDIDATE: &str = "candidate.sqlite";
const RETIRED_VERSION: i32 = i32::MAX;
const RELOCATION_KEY: &str = "core_state_location_v1";
pub(super) const INITIAL_AUTHORITY: &str = ".core-state-origin.json";
/// Root-level receipts must remain available to detect missing managed directories.
#[must_use]
pub fn is_core_root_receipt_name(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case(INITIAL_AUTHORITY) || name.eq_ignore_ascii_case(ACTIVE)
}
const INITIAL_KEY_PREFIX: &str = "core_state_origin_v1:";
const DIAGNOSTIC_SNAPSHOT: &str = "core-state-recovery.sqlite";
const DIAGNOSTIC_RECEIPT: &str = ".core-state-diagnostic-recovery.json";
const RECOVERY_AUTHORITY: &str = ".core-state-restored.json";
const RECOVERY_PREPARATION: &str = ".core-state-restore-preparation.json";
const MAX_RECORD: usize = 4096;

/// The recorded Core database is absent. The path is intentionally omitted from diagnostics.
#[derive(Debug)]
pub struct MissingCoreDatabase;

impl std::fmt::Display for MissingCoreDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Previously initialized Core database is missing; state was not recreated")
    }
}

impl std::error::Error for MissingCoreDatabase {}

#[derive(Debug, Serialize)]
pub struct FormalStateMigrationReceipt {
    pub schema_version: u8,
    pub source: PathBuf,
    pub destination: PathBuf,
    pub backup: PathBuf,
    pub store_schema_version: i32,
    pub recovered: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FormalStateRecoveryPreview {
    pub schema_version: u8,
    pub missing_database: PathBuf,
    pub snapshot: PathBuf,
    pub snapshot_blake3: String,
    pub store_schema_version: i32,
}

#[derive(Debug, Serialize)]
pub struct FormalStateRecoveryReceipt {
    pub schema_version: u8,
    pub missing_database: PathBuf,
    pub snapshot: PathBuf,
    pub snapshot_blake3: String,
    pub destination_root: PathBuf,
    pub destination_snapshot: PathBuf,
    pub store_schema_version: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileId {
    device: u64,
    inode: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RelocationRecord {
    schema_version: u8,
    id: i64,
    source_identity: FileId,
    destination_identity: FileId,
    backup_blake3: String,
    candidate_blake3: String,
    store_schema_version: i32,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryAuthority {
    schema_version: u8,
    relocation_id: i64,
    original_identity: FileId,
    restored_identity: FileId,
    snapshot_blake3: String,
    candidate_blake3: String,
    candidate_name: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveryPreparation {
    schema_version: u8,
    relocation_id: i64,
    original_identity: FileId,
    candidate_identity: FileId,
    snapshot_blake3: String,
}

struct StatePaths {
    root_receipt: PathBuf,
    witnessed: Option<RelocationRecord>,
    legacy: PathBuf,
    destination: PathBuf,
    state_directory: PathBuf,
}

impl StatePaths {
    fn at(root: &Path) -> Result<Self> {
        ensure!(
            root.is_absolute()
                && !root
                    .components()
                    .any(|component| component == Component::ParentDir),
            "Core state root must be an absolute path without parent traversal"
        );
        let state_directory = root.join("state");
        let legacy_directory = root.join("cache");
        for name in [DIAGNOSTIC_SNAPSHOT, DIAGNOSTIC_RECEIPT] {
            match fs::symlink_metadata(root.join(name)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
                Ok(_) => anyhow::bail!(
                    "A historical Core recovery directory cannot be used as an MFB state root"
                ),
            }
        }
        let _ = StoreFileIdentity::inspect(&state_directory, true)?;
        let _ = StoreFileIdentity::inspect(&legacy_directory, true)?;
        let root_receipt = root.join(ACTIVE);
        Ok(Self {
            witnessed: read_record(&root_receipt)?,
            root_receipt,
            legacy: legacy_directory.join(STORE_FILE_NAME),
            destination: state_directory.join(STORE_FILE_NAME),
            state_directory,
        })
    }

    fn backup_directory(&self, id: i64) -> PathBuf {
        self.state_directory.join(BACKUPS).join(id.to_string())
    }

    fn active_relocation(&self) -> Result<Option<RelocationRecord>> {
        let active = read_record(&self.state_directory.join(ACTIVE))?;
        if active.is_none() && self.witnessed.is_none() {
            return Ok(None);
        }
        let Some(prepared) = read_record(&self.state_directory.join(PENDING))? else {
            if active.is_none()
                && StoreFileIdentity::inspect_metadata(&self.state_directory.join(BACKUPS), true)?
                    .is_none()
                && !database_present(&self.destination)?
                && !database_present(&self.legacy)?
            {
                return Err(MissingCoreDatabase.into());
            }
            anyhow::bail!("Activated Core relocation lost its prepared authority; state retained");
        };
        ensure!(
            active.iter().chain(&self.witnessed).all(|r| *r == prepared),
            "Activated and prepared Core relocation records disagree; state retained"
        );
        Ok(active)
    }

    fn witness_relocation(&self, record: &RelocationRecord) -> Result<()> {
        if self.witnessed.is_none() && !publish_private_record(&self.root_receipt, record)? {
            ensure!(
                read_record(&self.root_receipt)?.as_ref() == Some(record),
                "Conflicting Core relocation at this root; state retained"
            );
        }
        Ok(())
    }
}

fn read_private_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    use std::io::Read;
    let Some(observed) = StoreFileIdentity::inspect(path, false)? else {
        return Ok(None);
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?.take(u64::try_from(MAX_RECORD + 1)?);
    ensure!(
        file.get_ref().metadata()?.is_file(),
        "Core authority record is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.get_ref().metadata()?;
        ensure!(
            metadata.dev() == observed.device
                && metadata.ino() == observed.inode
                && metadata.nlink() == 1,
            "Core authority record changed before it was opened"
        );
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_RECORD,
        "Core authority record exceeds its size limit"
    );
    ensure!(
        StoreFileIdentity::inspect(path, false)?.as_ref() == Some(&observed),
        "Core authority record changed while reading"
    );
    Ok(Some(
        serde_json::from_slice(&bytes).context("Read Core state authority record")?,
    ))
}

fn publish_private_record(path: &Path, record: &impl Serialize) -> Result<bool> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("Core record has no parent")?)?;
    serde_json::to_writer(&mut file, record)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => {
            crate::io_utils::sync_parent_directory(path)?;
            Ok(true)
        }
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error.into()),
    }
}

fn read_record(path: &Path) -> Result<Option<RelocationRecord>> {
    let Some(record): Option<RelocationRecord> = read_private_record(path)? else {
        return Ok(None);
    };
    ensure!(
        record.schema_version == 1
            && record.id > 0
            && (2..=super::STORE_SCHEMA_VERSION).contains(&record.store_schema_version)
            && valid_digest(&record.backup_blake3)
            && valid_digest(&record.candidate_blake3),
        "Unsupported or invalid Core relocation record; state retained"
    );
    Ok(Some(record))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InitialRecord {
    schema_version: u8,
    binding: String,
    nonce: i64,
}

impl InitialRecord {
    fn read(path: &Path) -> Result<Option<Self>> {
        let saved: Option<Self> = read_private_record(path)?;
        if let Some(record) = &saved {
            ensure!(
                record.schema_version == 1 && record.nonce > 0 && valid_digest(&record.binding),
                "Invalid Core initialization authority; state retained"
            );
        }
        Ok(saved)
    }
}

// The root record survives loss of the state or cache directory. Its counterpart
// in the database detects a valid but unrelated SQLite file even if an inode is reused.
pub(super) struct InitialAuthority {
    receipt: PathBuf,
    saved: Option<InitialRecord>,
    pub(super) require_existing: bool,
}

fn initial_binding(path: &Path) -> Result<String> {
    let file = StoreFileIdentity::inspect(path, false)?.context(MissingCoreDatabase)?;
    let mut hash = blake3::Hasher::new();
    hash.update(file.canonical.as_os_str().as_encoded_bytes());
    #[cfg(unix)]
    {
        hash.update(&file.device.to_le_bytes());
        hash.update(&file.inode.to_le_bytes());
    }
    Ok(hash.finalize().to_hex().to_string())
}

impl InitialAuthority {
    fn load(root: &Path, database: &Path, database_present: bool) -> Result<Self> {
        let receipt = root.join(INITIAL_AUTHORITY);
        let saved = InitialRecord::read(&receipt)?;
        if let Some(record) = &saved {
            ensure!(
                initial_binding(database)? == record.binding,
                "Invalid Core initialization authority or replaced database; state retained"
            );
        }
        let require_existing = database_present || saved.is_some();
        Ok(Self {
            receipt,
            saved,
            require_existing,
        })
    }

    fn database_record(conn: &Connection) -> Result<Option<InitialRecord>> {
        let mut statement = conn.prepare(
            "SELECT key,value FROM store_metadata WHERE key GLOB 'core_state_origin_v1:*' LIMIT 2",
        )?;
        let mut rows = statement.query([])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let key: String = row.get(0)?;
        let nonce: i64 = row.get(1)?;
        let binding = key
            .strip_prefix(INITIAL_KEY_PREFIX)
            .context("Invalid Core origin key")?;
        ensure!(
            rows.next()?.is_none() && valid_digest(binding) && nonce > 0,
            "Conflicting Core database initialization evidence; state retained"
        );
        Ok(Some(InitialRecord {
            schema_version: 1,
            binding: binding.to_owned(),
            nonce,
        }))
    }

    pub(super) fn verify(&self, path: &Path, conn: &Connection) -> Result<()> {
        if self.saved.is_none() && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='store_metadata')",
            [], |r| r.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let stored = Self::database_record(conn)?;
        if let Some(expected) = &self.saved {
            ensure!(
                stored.as_ref() == Some(expected),
                "Core database does not match its saved initialization authority; state retained"
            );
        } else if let Some(record) = stored {
            ensure!(
                initial_binding(path)? == record.binding,
                "Detached Core database belongs to another location; state retained"
            );
        }
        Ok(())
    }

    // Complete this before granting the first writer. A process interrupted
    // after the SQLite commit can republish only the same file-bound identity.
    pub(super) fn register(&self, path: &Path, conn: &mut Connection) -> Result<()> {
        if self.saved.is_some() {
            return Ok(());
        }
        let binding = initial_binding(path)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let record = if let Some(existing) = Self::database_record(&tx)? {
            ensure!(
                existing.binding == binding,
                "Core initialization database changed"
            );
            existing
        } else {
            let nonce: i64 =
                tx.query_row("SELECT (random() & 4611686018427387903) + 1", [], |r| {
                    r.get(0)
                })?;
            tx.execute(
                "INSERT INTO store_metadata(key,value) VALUES(?1,?2)",
                rusqlite::params![format!("{INITIAL_KEY_PREFIX}{binding}"), nonce],
            )?;
            InitialRecord {
                schema_version: 1,
                binding,
                nonce,
            }
        };
        tx.commit()?;
        ensure!(
            record.binding == initial_binding(path)?,
            "Core database moved during initialization"
        );
        let current = StorePathBinding::new(path)?
            .open(false, false)?
            .context("Core database disappeared before initialization was published")?;
        ensure!(
            Self::database_record(&current)?.as_ref() == Some(&record),
            "Core database identity changed before initialization was published"
        );
        crate::io_utils::sync_parent_directory(path)?;
        if !publish_private_record(&self.receipt, &record)? {
            ensure!(
                read_private_record::<InitialRecord>(&self.receipt)?.as_ref() == Some(&record),
                "Conflicting concurrent Core initialization; state retained"
            );
            crate::io_utils::sync_parent_directory(&self.receipt)?;
        }
        Ok(())
    }
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn file_id(path: &Path) -> Result<FileId> {
    #[cfg(unix)]
    {
        let identity =
            StoreFileIdentity::inspect(path, false)?.context("Core state file is missing")?;
        Ok(FileId {
            device: identity.device,
            inode: identity.inode,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        anyhow::bail!("This platform cannot verify relocated SQLite file identity")
    }
}

fn retirement_id(conn: &Connection) -> Result<Option<i64>> {
    let version: Option<i32> = conn
        .query_row(
            "SELECT value FROM store_metadata WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if version != Some(RETIRED_VERSION) {
        return Ok(None);
    }
    let id: i64 = conn
        .query_row(
            "SELECT value FROM store_metadata WHERE key=?1",
            [RELOCATION_KEY],
            |row| row.get(0),
        )
        .context("Retired Core store has no relocation identity")?;
    ensure!(id > 0, "Retired Core store relocation identity is invalid");
    Ok(Some(id))
}

fn database_present(path: &Path) -> Result<bool> {
    let binding = StorePathBinding::new(path)?;
    let present = StoreFileIdentity::inspect(path, false)?.is_some();
    let sidecars = binding.inspect_sidecars()?;
    if !present && sidecars {
        ensure!(
            StoreFileIdentity::inspect(path, false)?.is_some(),
            "Core state database is absent while journal evidence remains"
        );
        return Ok(true);
    }
    Ok(present)
}

fn check_active(paths: &StatePaths, active: &RelocationRecord, legacy_present: bool) -> Result<()> {
    let current = file_id(&paths.destination)?;
    let recovery: Option<RecoveryAuthority> =
        read_private_record(&paths.state_directory.join(RECOVERY_AUTHORITY))?;
    let restored = recovery.as_ref().is_some_and(|r| {
        r.schema_version == 1
            && r.relocation_id == active.id
            && r.original_identity == active.destination_identity
            && r.snapshot_blake3 == active.backup_blake3
            && valid_digest(&r.candidate_blake3)
            && r.restored_identity == current
    });
    ensure!(
        current == active.destination_identity || restored,
        "Relocated Core store is missing or replaced; restore verified state before continuing"
    );
    if legacy_present {
        ensure!(
            file_id(&paths.legacy)? == active.source_identity,
            "Conflicting database appeared at the retired Core location"
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreBackupOrigin {
    MatchedRootRecord,
    Unconfirmed,
}

#[derive(Debug, PartialEq, Eq)]
struct CoreBackupAuthority {
    root: StoreFileIdentity,
    relocation: Option<RelocationRecord>,
    root_witness: Option<RelocationRecord>,
    initial: Option<InitialRecord>,
}

impl CoreBackupAuthority {
    fn read(root: &Path) -> Result<Option<Self>> {
        let paths = StatePaths::at(root)?;
        // Bind a configured directory alias to the root that supplied the records.
        let root_id = StoreFileIdentity::inspect(&root.canonicalize()?, true)?
            .context("Expected Core state root is missing")?;
        // A surviving root receipt can identify a portable backup even when both
        // storage directories are gone. It cannot authorize a live connection.
        let relocation = match paths.active_relocation() {
            Err(error) if paths.witnessed.is_some() && error.is::<MissingCoreDatabase>() => None,
            result => result?,
        };
        if relocation.is_none()
            && (read_record(&paths.state_directory.join(PENDING))?.is_some()
                || paths.state_directory.join(BACKUPS).try_exists()?)
        {
            return Ok(None);
        }
        let initial = InitialRecord::read(&root.join(INITIAL_AUTHORITY))?;
        if relocation.is_none() && paths.witnessed.is_none() && initial.is_none() {
            return Ok(None);
        }
        Ok(Some(Self {
            root: root_id,
            relocation,
            root_witness: paths.witnessed,
            initial,
        }))
    }
}

/// Match a verified standalone snapshot to the authority recorded in a state root.
/// The active database may be missing. A match gives no evidence of later commits.
///
/// # Errors
/// Returns an error for unsafe paths, invalid records or a conflicting snapshot.
/// A root without complete authority evidence yields an unconfirmed result.
pub fn check_core_backup_origin(root: &Path, snapshot: &Connection) -> Result<CoreBackupOrigin> {
    let Some(authority) = CoreBackupAuthority::read(root)? else {
        return Ok(CoreBackupOrigin::Unconfirmed);
    };
    validate_opened(
        snapshot,
        authority
            .relocation
            .as_ref()
            .or(authority.root_witness.as_ref())
            .map(|record| record.id),
    )?;
    if let Some(origin) = &authority.initial {
        ensure!(
            InitialAuthority::database_record(snapshot)?.as_ref() == Some(origin),
            "Core backup does not match the root's initialization record"
        );
    }
    ensure!(
        CoreBackupAuthority::read(root)?.as_ref() == Some(&authority),
        "Core root or its authority records changed during backup verification; retry"
    );
    Ok(CoreBackupOrigin::MatchedRootRecord)
}

/// Locate the sole authoritative formal database without creating directories or data.
///
/// # Errors
/// Rejects unfinished relocations, incompatible locators and ambiguous/unsafe state paths.
pub fn formal_store_path_at(root: &Path) -> Result<PathBuf> {
    Ok(resolve(root, false)?.path)
}

/// Recheck that maintenance opened the current Core authority.
/// # Errors
/// Rejects path changes, incomplete relocation and a mismatched relocation identity.
pub fn verify_formal_store_connection(
    root: &Path,
    path: &Path,
    connection: &Connection,
) -> Result<()> {
    let location = resolve(root, false)?;
    ensure!(
        location.path == path,
        "Core database location changed during maintenance; retry the operation"
    );
    validate_opened(connection, location.relocation_id)?;
    if let Some(origin) = location.origin {
        origin.verify(path, connection)?;
    }
    Ok(())
}

pub(super) struct StoreLocation {
    pub(super) path: PathBuf,
    pub(super) relocation_id: Option<i64>,
    pub(super) origin: Option<InitialAuthority>,
}

pub(super) fn resolve(root: &Path, write: bool) -> Result<StoreLocation> {
    let paths = StatePaths::at(root)?;
    let active = paths.active_relocation()?;
    let legacy_present = database_present(&paths.legacy)?;
    let destination_present = database_present(&paths.destination)?;
    if let Some(active) = active {
        ensure!(destination_present, MissingCoreDatabase);
        check_active(&paths, &active, legacy_present)?;
        if write && paths.witnessed.is_none() {
            let conn = StorePathBinding::new(&paths.destination)?
                .open(false, false)?
                .context(MissingCoreDatabase)?;
            validate_opened(&conn, Some(active.id))?;
            paths.witness_relocation(&active)?;
        }
        return Ok(StoreLocation {
            path: paths.destination,
            relocation_id: Some(active.id),
            origin: None,
        });
    }
    ensure!(
        paths.witnessed.is_none(),
        "Core relocation activation is incomplete; rerun the explicit migration before processing"
    );
    if let Some(pending) = read_record(&paths.state_directory.join(PENDING))? {
        let legacy = StorePathBinding::new(&paths.legacy)?
            .open(false, false)?
            .context("Prepared relocation lost its legacy Core source")?;
        ensure!(
            legacy_present
                && !destination_present
                && file_id(&paths.legacy)? == pending.source_identity
                && retirement_id(&legacy)?.is_none(),
            "Core state relocation is incomplete; rerun the explicit Core migration before processing"
        );
        let origin = InitialAuthority::load(root, &paths.legacy, true)?;
        return Ok(StoreLocation {
            path: paths.legacy,
            relocation_id: None,
            origin: Some(origin),
        });
    }
    ensure!(
        !(legacy_present && destination_present),
        "Both Core state locations exist without a verified relocation locator"
    );
    let database = if legacy_present {
        paths.legacy
    } else {
        ensure!(
            !paths.state_directory.join(BACKUPS).try_exists()?,
            "Core relocation authority is missing; verify the protected backup before continuing"
        );
        paths.destination
    };
    let origin = InitialAuthority::load(root, &database, legacy_present || destination_present)?;
    Ok(StoreLocation {
        path: database,
        relocation_id: None,
        origin: Some(origin),
    })
}

pub(super) fn validate_opened(conn: &Connection, id: Option<i64>) -> Result<()> {
    let has_metadata = id.is_some() || conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='store_metadata')",
        [], |row| row.get::<_, bool>(0),
    )?;
    let stored = if has_metadata {
        conn.query_row(
            "SELECT value FROM store_metadata WHERE key=?1",
            [RELOCATION_KEY],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };
    ensure!(
        stored == id,
        "Core store relocation identity does not match its authority; verify the protected state before use"
    );
    Ok(())
}

/// Relocate the recognized legacy Core SQLite store on an idle installation.
///
/// # Errors
/// Leaves legacy data and verified backups in place on interruption or incompatible state.
/// Recover a consistent interruption by repeating this explicit operation.
pub fn migrate_formal_state_location() -> Result<FormalStateMigrationReceipt> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let _lease = crate::production_lock::acquire_production_lease()?;
        migrate_at(&crate::process_lock::inspect_mfb_root_path()?)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("Core relocation requires durable directory synchronization on this platform")
}

/// Inspect the rollback snapshot of a missing, previously activated Core store.
///
/// # Errors
/// Rejects live or conflicting state, unverified backups and unsupported platforms.
pub fn inspect_formal_state_recovery() -> Result<FormalStateRecoveryPreview> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    return migration::recovery_preview_at(&crate::process_lock::inspect_mfb_root_path()?);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("Core recovery requires supported native path identity and atomic publication")
}

/// Export a previously observed historical snapshot for diagnostics in a new private directory.
///
/// # Errors
/// Rejects stale acknowledgments, unsafe output locations, and activated state that is not missing.
pub fn restore_formal_state_snapshot_to(
    destination_root: &Path,
    expected_snapshot_blake3: &str,
) -> Result<FormalStateRecoveryReceipt> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let _lease = crate::production_lock::acquire_production_lease()?;
        migration::restore_snapshot_at(
            &crate::process_lock::inspect_mfb_root_path()?,
            destination_root,
            expected_snapshot_blake3,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (destination_root, expected_snapshot_blake3);
        anyhow::bail!(
            "Core recovery requires supported native path identity and atomic publication"
        )
    }
}

/// Restore the verified pre-relocation snapshot to a missing active Core store.
/// Later changes are lost; the original snapshot and relocation records remain intact.
pub fn recover_formal_state(expected_snapshot_blake3: &str) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let _lease = crate::production_lock::acquire_production_lease()?;
        migration::recover_at(
            &crate::process_lock::inspect_mfb_root_path()?,
            expected_snapshot_blake3,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = expected_snapshot_blake3;
        anyhow::bail!("Core recovery is unsupported on this platform")
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod migration {
    use super::{
        ACTIVE, BACKUP, BACKUPS, CANDIDATE, Component, Connection, Context, DIAGNOSTIC_RECEIPT,
        DIAGNOSTIC_SNAPSHOT, FileId, FormalStateMigrationReceipt, FormalStateRecoveryPreview,
        FormalStateRecoveryReceipt, OptionalExtension, PENDING, Path, PathBuf, RECOVERY_AUTHORITY,
        RECOVERY_PREPARATION, RELOCATION_KEY, RETIRED_VERSION, RecoveryAuthority,
        RecoveryPreparation, RelocationRecord, Result, StatePaths, StoreFileIdentity,
        StorePathBinding, check_active, create_private_state_directory, database_present, ensure,
        file_id, fs, read_record, retirement_id, schema_version, valid_digest, validate_opened,
    };
    use rusqlite::TransactionBehavior;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    fn write_record(path: &Path, record: &RelocationRecord) -> Result<()> {
        if super::publish_private_record(path, record)? {
            Ok(())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into())
        }
    }

    fn digest(path: &Path) -> Result<String> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let before = file_id(path)?;
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.dev() == before.device
                && metadata.ino() == before.inode
                && metadata.nlink() == 1,
            "Relocation snapshot changed before it was opened"
        );
        let mut hash = blake3::Hasher::new();
        hash.update_reader(&mut file)?;
        let current = file.metadata()?;
        ensure!(
            current.len() == metadata.len()
                && current.mtime() == metadata.mtime()
                && current.mtime_nsec() == metadata.mtime_nsec()
                && current.ctime() == metadata.ctime()
                && current.ctime_nsec() == metadata.ctime_nsec(),
            "Relocation snapshot bytes changed while reading"
        );
        ensure!(
            file_id(path)? == before,
            "Relocation snapshot was replaced while reading"
        );
        Ok(hash.finalize().to_hex().to_string())
    }

    fn private_directory(path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(path) {
            Ok(()) => crate::io_utils::sync_parent_directory(path)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = StoreFileIdentity::inspect_metadata(path, true)?
            .context("Relocation directory disappeared")?;
        // SAFETY: geteuid does not access memory.
        let owner = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == owner && metadata.mode().trailing_zeros() >= 6,
            "Core relocation directory must be owned by and private to this user"
        );
        Ok(())
    }

    fn existing_private_directory(path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let metadata = StoreFileIdentity::inspect_metadata(path, true)?
            .context("Core recovery backup directory does not exist")?;
        // SAFETY: geteuid does not access memory.
        let owner = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == owner && metadata.mode().trailing_zeros() >= 6,
            "Core recovery backup directory must be owned by and private to this user"
        );
        Ok(())
    }

    fn inspect_database(conn: &Connection) -> Result<i32> {
        let version =
            schema_version(conn)?.context("Core relocation source has no recognized schema")?;
        ensure!(
            version >= 2,
            "Open the recognized CRC32 Core state in a compatible worker before relocating"
        );
        let mut integrity = conn.prepare("PRAGMA integrity_check")?;
        let mut results = integrity.query([])?;
        ensure!(
            results
                .next()?
                .context("Core integrity check produced no result")?
                .get::<_, String>(0)?
                == "ok"
                && results.next()?.is_none(),
            "Core SQLite integrity check failed; state retained"
        );
        ensure!(
            conn.prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none(),
            "Core SQLite foreign-key check failed; state retained"
        );
        let mut statement = conn.prepare(
            "SELECT payload,payload_blake3 FROM blob_store WHERE namespace NOT IN (?1,?2)",
        )?;
        let mut rows =
            statement.query([super::super::NS_PATH_TREE, super::super::NS_GATE1_PROOF])?;
        while let Some(row) = rows.next()? {
            ensure!(
                blake3::hash(row.get_ref(0)?.as_blob()?)
                    .as_bytes()
                    .as_slice()
                    == row.get_ref(1)?.as_blob()?,
                "Protected Core payload failed BLAKE3 validation; state retained"
            );
        }
        crate::fast_img_store::inspect_integrity(conn)?;
        Ok(version)
    }

    fn snapshot(path: &Path) -> Result<Connection> {
        StorePathBinding::new(path)?
            .open(false, false)?
            .context("Required relocation snapshot is missing")
    }

    fn validate_snapshot(
        path: &Path,
        expected_blake3: &str,
        version: i32,
        id: Option<i64>,
    ) -> Result<()> {
        ensure!(
            !StorePathBinding::new(path)?.inspect_sidecars()?,
            "Core relocation snapshot has unexpected SQLite sidecars"
        );
        ensure!(
            digest(path)? == expected_blake3,
            "Core relocation snapshot BLAKE3 changed"
        );
        let connection = snapshot(path)?;
        ensure!(
            inspect_database(&connection)? == version,
            "Core relocation snapshot schema changed"
        );
        let actual: Option<i64> = connection
            .query_row(
                "SELECT value FROM store_metadata WHERE key=?1",
                [RELOCATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        ensure!(actual == id, "Core relocation snapshot identity changed");
        Ok(())
    }

    pub(super) fn recovery_preview_at(root: &Path) -> Result<FormalStateRecoveryPreview> {
        let paths = StatePaths::at(root)?;
        let active = paths
            .active_relocation()?
            .context("Core has no activated relocation record to recover")?;
        ensure!(
            !database_present(&paths.destination)?,
            "Activated Core database still exists; diagnostic recovery never replaces it"
        );
        if database_present(&paths.legacy)? {
            ensure!(
                file_id(&paths.legacy)? == active.source_identity
                    && retirement_id(&snapshot(&paths.legacy)?)? == Some(active.id),
                "The previous Core location no longer matches its retirement fence"
            );
        }
        let backup_dir = paths.backup_directory(active.id);
        for directory in [
            &paths.state_directory,
            &paths.state_directory.join(BACKUPS),
            &backup_dir,
        ] {
            existing_private_directory(directory)?;
        }
        let snapshot = backup_dir.join(BACKUP);
        validate_snapshot(
            &snapshot,
            &active.backup_blake3,
            active.store_schema_version,
            None,
        )?;
        Ok(FormalStateRecoveryPreview {
            schema_version: 1,
            missing_database: paths.destination,
            snapshot,
            snapshot_blake3: active.backup_blake3,
            store_schema_version: active.store_schema_version,
        })
    }

    pub(super) fn recover_at(root: &Path, expected: &str) -> Result<()> {
        let preview = recovery_preview_at(root)?;
        ensure!(
            valid_digest(expected) && preview.snapshot_blake3 == expected,
            "Acknowledged snapshot does not match the verified Core recovery backup"
        );
        let paths = StatePaths::at(root)?;
        let active = paths
            .active_relocation()?
            .context("Missing active Core authority")?;
        ensure!(
            paths.witnessed.as_ref() == Some(&active),
            "Missing root Core authority witness"
        );
        let dir = paths.backup_directory(active.id);
        let authority_path = paths.state_directory.join(RECOVERY_AUTHORITY);
        let authority: RecoveryAuthority = if let Some(record) =
            super::read_private_record(&authority_path)?
        {
            record
        } else {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let path = dir.join(".restore-candidate.sqlite");
            let prep_path = paths.state_directory.join(RECOVERY_PREPARATION);
            let prep: RecoveryPreparation = if let Some(prep) =
                super::read_private_record(&prep_path)?
            {
                prep
            } else {
                let output = fs::OpenOptions::new().write(true).create_new(true).mode(0o600)
                            .open(&path).context("An unconfirmed Core recovery candidate already exists; retain it for inspection")?;
                output.sync_all()?;
                crate::io_utils::sync_parent_directory(&path)?;
                let prep = RecoveryPreparation {
                    schema_version: 1,
                    relocation_id: active.id,
                    original_identity: active.destination_identity,
                    candidate_identity: file_id(&path)?,
                    snapshot_blake3: expected.to_owned(),
                };
                ensure!(
                    super::publish_private_record(&prep_path, &prep)?,
                    "Conflicting Core recovery preparation"
                );
                prep
            };
            ensure!(
                prep.schema_version == 1
                    && prep.relocation_id == active.id
                    && prep.original_identity == active.destination_identity
                    && prep.snapshot_blake3 == expected
                    && file_id(&path)? == prep.candidate_identity,
                "Core recovery preparation changed"
            );
            ensure!(
                !StorePathBinding::new(&path)?.inspect_sidecars()?,
                "Core recovery candidate has journal evidence; retain it for inspection"
            );
            let mut source = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&preview.snapshot)?;
            let mut output = fs::OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(&path)?;
            let info = output.metadata()?;
            ensure!(
                info.is_file()
                    && info.nlink() == 1
                    && info.dev() == prep.candidate_identity.device
                    && info.ino() == prep.candidate_identity.inode,
                "Core recovery candidate changed before opening"
            );
            output.set_len(0)?;
            std::io::copy(&mut source, &mut output)?;
            output.sync_all()?;
            drop(output);
            validate_snapshot(&path, expected, active.store_schema_version, None)?;
            let candidate = StorePathBinding::new(&path)?
                .open(true, false)?
                .context("Core recovery candidate disappeared")?;
            candidate.pragma_update(None, "synchronous", "FULL")?;
            candidate.execute(
                "INSERT INTO store_metadata VALUES (?1,?2)",
                rusqlite::params![RELOCATION_KEY, active.id],
            )?;
            drop(candidate);
            synchronize_snapshot(&path)?;
            let candidate_blake3 = digest(&path)?;
            validate_snapshot(
                &path,
                &candidate_blake3,
                active.store_schema_version,
                Some(active.id),
            )?;
            let restored_identity = file_id(&path)?;
            let record = RecoveryAuthority {
                schema_version: 1,
                relocation_id: active.id,
                original_identity: active.destination_identity,
                restored_identity,
                snapshot_blake3: expected.to_owned(),
                candidate_blake3,
                candidate_name: path
                    .file_name()
                    .context("Missing candidate name")?
                    .to_string_lossy()
                    .into_owned(),
            };
            ensure!(
                super::publish_private_record(&authority_path, &record)?,
                "Conflicting recovery authority"
            );
            record
        };
        ensure!(
            authority.schema_version == 1
                && authority.relocation_id == active.id
                && authority.original_identity == active.destination_identity
                && authority.snapshot_blake3 == expected
                && authority.candidate_name.starts_with(".restore-")
                && Path::new(&authority.candidate_name).components().count() == 1,
            "Core recovery authority conflicts with the active relocation"
        );
        let candidate = dir.join(&authority.candidate_name);
        ensure!(file_id(&candidate).context("Prepared Core recovery candidate is missing; retain the evidence and recover the previously restored database")? == authority.restored_identity, "Core recovery candidate identity changed");
        validate_snapshot(
            &candidate,
            &authority.candidate_blake3,
            active.store_schema_version,
            Some(active.id),
        )?;
        ensure!(
            recovery_preview_at(root)? == preview,
            "Core recovery evidence changed before publication"
        );
        rename_unoccupied(&candidate, &paths.destination)?;
        crate::io_utils::sync_parent_directory(&candidate)?;
        crate::io_utils::sync_parent_directory(&paths.destination)?;
        check_active(&paths, &active, database_present(&paths.legacy)?)?;
        Ok(())
    }

    fn recovery_target(original_root: &Path, destination: &Path) -> Result<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            destination.is_absolute()
                && !destination
                    .components()
                    .any(|part| matches!(part, Component::ParentDir | Component::CurDir)),
            "Core recovery destination must use an absolute path without traversal"
        );
        let parent = destination
            .parent()
            .context("Core recovery destination has no parent directory")?;
        let name = destination
            .file_name()
            .context("Core recovery destination has no directory name")?;
        let canonical = parent.canonicalize()?;
        ensure!(
            parent == canonical,
            "Core recovery destination parent uses an alias; select its canonical path"
        );
        let parent_info = fs::symlink_metadata(&canonical)?;
        ensure!(
            parent_info.is_dir() && !parent_info.is_symlink(),
            "Core recovery parent is not a real directory"
        );
        // SAFETY: geteuid does not access memory.
        let owner = unsafe { libc::geteuid() };
        ensure!(
            parent_info.uid() == owner && parent_info.mode() & 0o022 == 0,
            "Core recovery destination parent must be owned by and writable only by this user"
        );
        for ancestor in canonical.ancestors() {
            match fs::symlink_metadata(ancestor.join(".git")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
                Ok(_) => anyhow::bail!("Core recovery destination is inside a Git worktree"),
            }
        }
        let destination = canonical.join(name);
        let original = original_root.canonicalize()?;
        ensure!(
            !destination.starts_with(&original) && !original.starts_with(&destination),
            "Core recovery destination must be outside the authoritative MFB root"
        );
        match fs::symlink_metadata(&destination) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(destination),
            Err(error) => Err(error.into()),
            Ok(_) => anyhow::bail!("Core recovery destination already exists; no files replaced"),
        }
    }

    pub(super) fn restore_snapshot_at(
        original_root: &Path,
        destination_root: &Path,
        expected_snapshot_blake3: &str,
    ) -> Result<FormalStateRecoveryReceipt> {
        use std::os::unix::fs::OpenOptionsExt;

        ensure!(
            valid_digest(expected_snapshot_blake3),
            "Core recovery requires a valid acknowledged snapshot hash"
        );
        let preview = recovery_preview_at(original_root)?;
        ensure!(
            preview.snapshot_blake3 == expected_snapshot_blake3,
            "Acknowledged snapshot does not match the verified Core recovery backup"
        );
        let destination_root = recovery_target(original_root, destination_root)?;
        let parent = destination_root
            .parent()
            .context("Missing Core recovery destination parent")?;
        let staging = tempfile::Builder::new()
            .prefix(".mfb-core-recovery-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        existing_private_directory(staging.path())?;
        let staged_snapshot = staging.path().join(DIAGNOSTIC_SNAPSHOT);
        let mut source = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&preview.snapshot)?;
        ensure!(
            source.metadata()?.is_file(),
            "Core recovery snapshot is no longer a regular file"
        );
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged_snapshot)?;
        std::io::copy(&mut source, &mut output)?;
        output.sync_all()?;
        drop(output);
        validate_snapshot(
            &staged_snapshot,
            &preview.snapshot_blake3,
            preview.store_schema_version,
            None,
        )?;
        fs::set_permissions(&staged_snapshot, fs::Permissions::from_mode(0o400))?;
        crate::io_utils::sync_committed_file_and_parent(&staged_snapshot)?;
        let result = FormalStateRecoveryReceipt {
            schema_version: 1,
            missing_database: preview.missing_database.clone(),
            snapshot: preview.snapshot.clone(),
            snapshot_blake3: preview.snapshot_blake3.clone(),
            destination_snapshot: destination_root.join(DIAGNOSTIC_SNAPSHOT),
            destination_root: destination_root.clone(),
            store_schema_version: preview.store_schema_version,
        };
        let marker = staging.path().join(DIAGNOSTIC_RECEIPT);
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker)?;
        serde_json::to_writer(&file, &result)?;
        file.set_permissions(fs::Permissions::from_mode(0o400))?;
        file.sync_all()?;
        crate::io_utils::sync_parent_directory(&marker)?;
        ensure!(
            recovery_target(original_root, &destination_root)? == destination_root,
            "Core recovery destination changed before publication"
        );
        ensure!(
            recovery_preview_at(original_root)? == preview,
            "Core recovery evidence changed before publication"
        );
        rename_unoccupied(staging.path(), &destination_root)?;
        crate::io_utils::sync_parent_directory(&destination_root).context(
            "Core recovery directory was published but its parent could not be synchronized",
        )?;
        Ok(result)
    }

    fn synchronize_snapshot(path: &Path) -> Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        crate::io_utils::sync_committed_file_and_parent(path)?;
        Ok(())
    }

    fn copy_snapshot(source: &Connection, destination: &Path) -> Result<()> {
        let mut output = StorePathBinding::new(destination)?
            .open(true, true)?
            .context("Core rollback snapshot destination could not be opened")?;
        output.pragma_update(None, "synchronous", "FULL")?;
        super::super::copy_sqlite_snapshot(source, &mut output)?;
        drop(output);
        synchronize_snapshot(destination)
    }

    fn prepare(
        paths: &StatePaths,
        legacy: &Connection,
        source_identity: FileId,
        version: i32,
    ) -> Result<RelocationRecord> {
        let id: i64 = legacy.query_row("SELECT random() & 9223372036854775807", [], |row| {
            row.get(0)
        })?;
        ensure!(id > 0, "Core relocation identity generation failed");
        let backups = paths.state_directory.join(BACKUPS);
        private_directory(&backups)?;
        let dir = paths.backup_directory(id);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        crate::io_utils::sync_parent_directory(&dir)?;
        let backup = dir.join(BACKUP);
        let reader = snapshot(&paths.legacy)?;
        copy_snapshot(&reader, &backup)?;
        drop(reader);
        let backup_blake3 = digest(&backup)?;
        validate_snapshot(&backup, &backup_blake3, version, None)?;

        let candidate = dir.join(CANDIDATE);
        fs::copy(&backup, &candidate)?;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o600))?;
        let copy = StorePathBinding::new(&candidate)?
            .open(true, false)?
            .context("Core candidate is missing")?;
        copy.pragma_update(None, "synchronous", "FULL")?;
        copy.execute(
            "INSERT INTO store_metadata VALUES (?1,?2)",
            rusqlite::params![RELOCATION_KEY, id],
        )?;
        drop(copy);
        synchronize_snapshot(&candidate)?;
        let candidate_blake3 = digest(&candidate)?;
        validate_snapshot(&candidate, &candidate_blake3, version, Some(id))?;
        let record = RelocationRecord {
            schema_version: 1,
            id,
            source_identity,
            destination_identity: file_id(&candidate)?,
            backup_blake3,
            candidate_blake3,
            store_schema_version: version,
        };
        write_record(&paths.state_directory.join(PENDING), &record)?;
        Ok(record)
    }

    fn fence_legacy(conn: &Connection, record: &RelocationRecord) -> Result<()> {
        let mut statement = conn.prepare(
            "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name",
        )?;
        let tables = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        conn.execute(
            "UPDATE store_metadata SET value=?1 WHERE key='schema_version'",
            [RETIRED_VERSION],
        )?;
        conn.execute(
            "INSERT INTO store_metadata VALUES (?1,?2)",
            rusqlite::params![RELOCATION_KEY, record.id],
        )?;
        for (index, name) in tables.iter().enumerate() {
            let name = name.replace('"', "\"\"");
            for action in ["INSERT", "UPDATE", "DELETE"] {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER mfb_retired_{index}_{action} BEFORE {action} ON \"{name}\"
                     BEGIN SELECT RAISE(ABORT,'Core store has been relocated'); END;"
                ))?;
            }
        }
        ensure!(
            retirement_id(conn)? == Some(record.id),
            "Core retirement fence readback failed"
        );
        Ok(())
    }

    fn receipt(
        paths: &StatePaths,
        record: &RelocationRecord,
        recovered: bool,
    ) -> FormalStateMigrationReceipt {
        FormalStateMigrationReceipt {
            schema_version: 1,
            source: paths.legacy.clone(),
            destination: paths.destination.clone(),
            backup: paths.backup_directory(record.id).join(BACKUP),
            store_schema_version: record.store_schema_version,
            recovered,
        }
    }

    fn publish(paths: &StatePaths, record: &RelocationRecord) -> Result<()> {
        let dir = paths.backup_directory(record.id);
        private_directory(&dir)?;
        let backup = dir.join(BACKUP);
        validate_snapshot(
            &backup,
            &record.backup_blake3,
            record.store_schema_version,
            None,
        )?;
        if !database_present(&paths.destination)? {
            let candidate = dir.join(CANDIDATE);
            validate_snapshot(
                &candidate,
                &record.candidate_blake3,
                record.store_schema_version,
                Some(record.id),
            )?;
            ensure!(
                file_id(&candidate)? == record.destination_identity,
                "Prepared Core store was replaced"
            );
            rename_unoccupied(&candidate, &paths.destination)?;
            crate::io_utils::sync_parent_directory(&candidate)?;
        }
        ensure!(
            file_id(&paths.destination)? == record.destination_identity,
            "Relocated Core store does not match its reserved identity"
        );
        validate_snapshot(
            &paths.destination,
            &record.candidate_blake3,
            record.store_schema_version,
            Some(record.id),
        )?;
        synchronize_snapshot(&paths.destination)?;
        paths.witness_relocation(record)?;
        write_record(&paths.state_directory.join(ACTIVE), record)?;
        Ok(())
    }

    fn rename_unoccupied(source: &Path, destination: &Path) -> Result<()> {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source = CString::new(source.as_os_str().as_bytes())?;
        let destination = CString::new(destination.as_os_str().as_bytes())?;
        #[cfg(target_os = "macos")]
        // SAFETY: The paths are live NUL-terminated strings.
        let status =
            unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        // SAFETY: The paths are live NUL-terminated strings.
        let status = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if status != 0 {
            return Err(std::io::Error::last_os_error())
                .context("Publish Core state without overwriting a destination");
        }
        Ok(())
    }

    pub(super) fn migrate_at(root: &Path) -> Result<FormalStateMigrationReceipt> {
        let paths = StatePaths::at(root)?;
        if let Some(active) = paths.active_relocation()? {
            let legacy_present = database_present(&paths.legacy)?;
            check_active(&paths, &active, legacy_present)?;
            if legacy_present {
                ensure!(
                    retirement_id(&snapshot(&paths.legacy)?)? == Some(active.id),
                    "Legacy database no longer has the matching retirement fence"
                );
            }
            validate_snapshot(
                &paths.backup_directory(active.id).join(BACKUP),
                &active.backup_blake3,
                active.store_schema_version,
                None,
            )?;
            validate_opened(&snapshot(&paths.destination)?, Some(active.id))?;
            paths.witness_relocation(&active)?;
            return Ok(receipt(&paths, &active, true));
        }
        let pending_path = paths.state_directory.join(PENDING);
        let pending = read_record(&pending_path)?;
        ensure!(
            pending.is_some() || !database_present(&paths.destination)?,
            "Existing Core destination has no migration authority"
        );
        let mut legacy = StorePathBinding::new(&paths.legacy)?
            .open(true, false)?
            .context("No legacy Core state to migrate")?;
        super::InitialAuthority::load(root, &paths.legacy, true)?.verify(&paths.legacy, &legacy)?;
        let source_identity = file_id(&paths.legacy)?;
        legacy.pragma_update(None, "synchronous", "FULL")?;
        let tx = legacy
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("Lock the legacy Core database without racing current writers")?;
        let recovered = pending.is_some();
        if let Some(retired) = retirement_id(&tx)? {
            let record =
                pending.context("Retired Core database has no pending relocation record")?;
            ensure!(
                retired == record.id && source_identity == record.source_identity,
                "Retired Core database does not match its prepared relocation record"
            );
            tx.commit()?;
            publish(&paths, &record)?;
            return Ok(receipt(&paths, &record, true));
        }
        ensure!(
            paths.witnessed.is_none(),
            "Previously sealed Core source lost its retirement fence; state retained"
        );
        let version = inspect_database(&tx)?;
        if let Some(previous) = pending {
            ensure!(
                !database_present(&paths.destination)?
                    && source_identity == previous.source_identity,
                "Unfenced Core relocation has a conflicting source or destination"
            );
            let previous_backup = paths.backup_directory(previous.id).join(BACKUP);
            validate_snapshot(
                &previous_backup,
                &previous.backup_blake3,
                previous.store_schema_version,
                None,
            )?;
            rename_unoccupied(
                &pending_path,
                &paths.backup_directory(previous.id).join(PENDING),
            )?;
            crate::io_utils::sync_parent_directory(&pending_path)?;
            crate::io_utils::sync_parent_directory(&previous_backup)?;
        }
        create_private_state_directory(&paths.state_directory)?;
        let record = prepare(&paths, &tx, source_identity, version)?;
        ensure!(
            file_id(&paths.legacy)? == source_identity,
            "Legacy Core store changed during snapshot"
        );
        fence_legacy(&tx, &record)?;
        tx.commit()
            .context("Commit Core relocation fence while holding the SQLite writer lock")?;
        crate::io_utils::sync_parent_directory(&paths.legacy)?;
        publish(&paths, &record)?;
        Ok(receipt(&paths, &record, recovered))
    }

    #[cfg(test)]
    mod tests {
        use super::super::{STORE_FILE_NAME, formal_store_path_at, verify_formal_store_connection};
        use super::*;

        fn seed(root: &Path) -> Result<StatePaths> {
            let paths = StatePaths::at(root)?;
            fs::create_dir(paths.legacy.parent().unwrap())?;
            let mut connection = StorePathBinding::new(&paths.legacy)?
                .open(true, true)?
                .unwrap();
            crate::mfb_sqlite_store::init_schema(&mut connection)?;
            crate::mfb_sqlite_store::upsert_blob(
                &connection,
                crate::mfb_sqlite_store::NS_CHECKPOINT,
                "first",
                1,
                None,
                b"checkpoint data",
                1,
            )?;
            crate::mfb_sqlite_store::upsert_blob(
                &connection,
                "unknown-state",
                "first",
                1,
                None,
                b"unknown retained data",
                2,
            )?;
            connection.execute_batch(
                "CREATE TABLE media_entries(id INTEGER PRIMARY KEY, private BLOB);
                 INSERT INTO media_entries VALUES(42,x'7265636F7264');
                 CREATE TABLE hidden_rowid(private TEXT);
                 INSERT INTO hidden_rowid(rowid,private) VALUES(5,'one'),(101,'two');
                 PRAGMA user_version=9;",
            )?;
            Ok(paths)
        }

        #[test]
        fn core_backup_origin_refuses_a_relocation_during_snapshot_inspection() -> Result<()> {
            use super::super::{CoreBackupOrigin, InitialAuthority, check_core_backup_origin};
            use std::cell::RefCell;

            let parent = tempfile::tempdir()?;
            let root = parent.path().join("state-root");
            fs::create_dir(&root)?;
            let paths = seed(&root)?;
            let mut source = StorePathBinding::new(&paths.legacy)?
                .open(true, false)?
                .unwrap();
            InitialAuthority::load(&root, &paths.legacy, true)?
                .register(&paths.legacy, &mut source)?;
            let backup = parent.path().join("synthetic-backup.sqlite");
            copy_snapshot(&source, &backup)?;
            drop(source);
            let backup_hash = digest(&backup)?;
            let mut verified = snapshot(&backup)?;
            assert_eq!(
                check_core_backup_origin(&root, &verified)?,
                CoreBackupOrigin::MatchedRootRecord
            );

            // A real SQLite read lock boundary lets relocation finish between the
            // first root observation and the query of the unchanged backup.
            let lock = Connection::open(&backup)?;
            lock.execute_batch("BEGIN EXCLUSIVE")?;
            thread_local! {
                static RELOCATE: RefCell<Option<Box<dyn FnOnce() -> bool>>> = const { RefCell::new(None) };
            }
            let (done, observation) = std::sync::mpsc::channel();
            let migrating_root = root.clone();
            RELOCATE.set(Some(Box::new(move || {
                let outcome = migrate_at(&migrating_root);
                drop(lock);
                let ok = outcome.is_ok();
                done.send(outcome).is_ok() && ok
            })));
            verified.busy_handler(Some(|_| RELOCATE.take().is_some_and(|relocate| relocate())))?;
            let checked = check_core_backup_origin(&root, &verified);
            observation.try_recv()??;
            let error = checked.unwrap_err();
            assert!(
                error.to_string().contains("authority records changed"),
                "{error:#}"
            );
            assert!(check_core_backup_origin(&root, &verified).is_err());
            assert_eq!(formal_store_path_at(&root)?, paths.destination);
            assert_eq!(digest(&backup)?, backup_hash);
            Ok(())
        }

        #[test]
        fn core_recovery_restores_formal_state_and_preserves_snapshot() -> Result<()> {
            let parent = tempfile::tempdir()?;
            let root = parent.path().canonicalize()?.join("original");
            fs::create_dir(&root)?;
            let _home = crate::common_utils::EnvGuard::set(
                crate::constants::ENV_MFB_HOME_ROOT,
                root.to_str().unwrap(),
            );
            let paths = seed(&root)?;
            let source = parent.path().canonicalize()?.join("synthetic-input");
            fs::create_dir(&source)?;
            let working = parent.path().canonicalize()?.join("synthetic-output");
            let marker =
                crate::pipeline::verification::WorkingCopyMarker::new(source, working.clone(), 1);
            crate::fast_img_store::write_marker(&marker).context("seed Fast IMG marker")?;
            let migration = migrate_at(&root).context("migrate synthetic state")?;
            // Migration and recovery normally run in a separate, idle process.
            *crate::mfb_sqlite_store::STORE_PATH_BINDING.lock().unwrap() = None;
            let backup = fs::read(&migration.backup)?;
            fs::rename(
                &paths.destination,
                paths.state_directory.join("lost-current.sqlite"),
            )?;
            let preview = recovery_preview_at(&root)?;
            assert!(recover_at(&root, &"0".repeat(64)).is_err());
            let active = paths.active_relocation()?.unwrap();
            let candidate = paths
                .backup_directory(active.id)
                .join(".restore-candidate.sqlite");
            fs::write(&candidate, b"interrupted synthetic copy")?;
            assert!(recover_at(&root, &preview.snapshot_blake3).is_err());
            assert_eq!(fs::read(&candidate)?, b"interrupted synthetic copy");
            let preparation = RecoveryPreparation {
                schema_version: 1,
                relocation_id: active.id,
                original_identity: active.destination_identity,
                candidate_identity: file_id(&candidate)?,
                snapshot_blake3: preview.snapshot_blake3.clone(),
            };
            assert!(super::super::publish_private_record(
                &paths.state_directory.join(RECOVERY_PREPARATION),
                &preparation
            )?);
            recover_at(&root, &preview.snapshot_blake3).context("recover interrupted candidate")?;
            assert_eq!(fs::read(&migration.backup)?, backup);
            let authority: RecoveryAuthority =
                super::super::read_private_record(&paths.state_directory.join(RECOVERY_AUTHORITY))?
                    .unwrap();
            let candidate = paths
                .backup_directory(authority.relocation_id)
                .join(&authority.candidate_name);
            fs::rename(&paths.destination, &candidate)?;
            recover_at(&root, &preview.snapshot_blake3)
                .context("recover interrupted publication")?;
            assert_eq!(
                super::super::formal_store_path_at(&root)?,
                paths.destination
            );
            assert_eq!(
                crate::fast_img_store::read_marker(&working).context("read restored marker")?,
                marker
            );
            assert_eq!(
                crate::pipeline::verification::resolve_working_copy_dir(&marker.src_dir, "jxl")?,
                working
            );
            crate::fast_img_store::write_marker(&marker)?;
            let conn = StorePathBinding::new(&paths.destination)?
                .open(true, false)?
                .unwrap();
            assert_eq!(
                crate::mfb_sqlite_store::read_blob(&conn, "unknown-state", "first", 1)?,
                Some(b"unknown retained data".to_vec())
            );
            crate::mfb_sqlite_store::upsert_blob(
                &conn,
                "unknown-state",
                "continued",
                1,
                None,
                b"new",
                3,
            )?;
            drop(conn);
            assert_eq!(
                super::super::formal_store_path_at(&root)?,
                paths.destination
            );
            assert!(recover_at(&root, &preview.snapshot_blake3).is_err());
            *crate::mfb_sqlite_store::STORE_PATH_BINDING.lock().unwrap() = None;
            Ok(())
        }

        #[test]
        fn core_snapshot_recovery_exports_exact_historical_bytes_without_reactivating_authority()
        -> Result<()> {
            let parent = tempfile::tempdir()?;
            let parent = parent.path().canonicalize()?;
            let root = parent.join("original");
            fs::create_dir(&root)?;
            let paths = seed(&root)?;
            let migration = migrate_at(&root)?;
            assert!(recovery_preview_at(&root).is_err());
            let current = StorePathBinding::new(&paths.destination)?
                .open(true, false)?
                .unwrap();
            crate::mfb_sqlite_store::upsert_blob(
                &current,
                "unknown-state",
                "latest",
                1,
                None,
                b"post-cutover",
                3,
            )?;
            drop(current);
            let held = paths.state_directory.join("held-current.sqlite");
            fs::rename(&paths.destination, &held)?;

            let preview = recovery_preview_at(&root)?;
            assert_eq!(preview.missing_database, paths.destination);
            assert_eq!(preview.snapshot, migration.backup);
            let before = [
                fs::read(&preview.snapshot)?,
                fs::read(&held)?,
                fs::read(paths.state_directory.join(ACTIVE))?,
                fs::read(paths.state_directory.join(PENDING))?,
                fs::read(&paths.legacy)?,
            ];
            let destination = parent.join("diagnostic");
            assert!(restore_snapshot_at(&root, &destination, &"0".repeat(64)).is_err());
            assert!(!destination.exists());
            let exported = restore_snapshot_at(&root, &destination, &preview.snapshot_blake3)?;
            assert_eq!(
                exported.destination_snapshot,
                destination.join(DIAGNOSTIC_SNAPSHOT)
            );
            assert_eq!(fs::read(&exported.destination_snapshot)?, before[0]);
            assert_eq!(
                fs::metadata(&exported.destination_snapshot)?
                    .permissions()
                    .mode()
                    & 0o777,
                0o400
            );
            assert_eq!(
                fs::metadata(&destination)?.permissions().mode() & 0o777,
                0o700
            );
            let receipt: serde_json::Value =
                serde_json::from_slice(&fs::read(destination.join(DIAGNOSTIC_RECEIPT))?)?;
            assert_eq!(receipt["snapshot_blake3"], preview.snapshot_blake3);
            let diagnostic = snapshot(&exported.destination_snapshot)?;
            assert!(
                crate::mfb_sqlite_store::read_blob(&diagnostic, "unknown-state", "latest", 1)?
                    .is_none()
            );
            assert_eq!(
                crate::mfb_sqlite_store::read_blob(&diagnostic, "unknown-state", "first", 1)?,
                Some(b"unknown retained data".to_vec())
            );
            assert!(restore_snapshot_at(&root, &destination, &preview.snapshot_blake3).is_err());
            let alias = parent.join("alias");
            std::os::unix::fs::symlink(&destination, &alias)?;
            assert!(formal_store_path_at(&alias).is_err());
            assert!(formal_store_path_at(&destination).is_err());
            assert!(formal_store_path_at(&root).is_err());
            assert!(!paths.destination.exists() && !destination.join("state").exists());
            assert_eq!(
                [
                    fs::read(&preview.snapshot)?,
                    fs::read(&held)?,
                    fs::read(paths.state_directory.join(ACTIVE))?,
                    fs::read(paths.state_directory.join(PENDING))?,
                    fs::read(&paths.legacy)?,
                ],
                before
            );
            Ok(())
        }

        #[test]
        fn core_snapshot_recovery_refuses_changed_backups_or_destinations_and_orphaned_sidecars()
        -> Result<()> {
            let parent = tempfile::tempdir()?;
            let parent = parent.path().canonicalize()?;
            let root = parent.join("original");
            fs::create_dir(&root)?;
            let paths = seed(&root)?;
            let migration = migrate_at(&root)?;
            fs::rename(
                &paths.destination,
                paths.state_directory.join("held-current.sqlite"),
            )?;
            let orphan = paths.destination.with_extension("sqlite-wal");
            fs::write(&orphan, b"possibly newer transactions")?;
            assert!(recovery_preview_at(&root).is_err());
            assert_eq!(fs::read(&orphan)?, b"possibly newer transactions");
            fs::remove_file(orphan)?;
            let preview = recovery_preview_at(&root)?;

            let git = parent.join("git");
            fs::create_dir(&git)?;
            fs::write(git.join(".git"), b"synthetic worktree marker")?;
            let alias = parent.join("alias");
            std::os::unix::fs::symlink(&root, &alias)?;
            for path in [
                &root.join("overlap"),
                &git.join("private"),
                &alias.join("alias-overlap"),
            ] {
                assert!(restore_snapshot_at(&root, path, &preview.snapshot_blake3).is_err());
                assert!(!path.exists());
            }
            let destination = parent.join("diagnostic");
            fs::create_dir(&destination)?;
            fs::write(destination.join("existing"), b"retained")?;
            assert!(restore_snapshot_at(&root, &destination, &preview.snapshot_blake3).is_err());
            assert_eq!(fs::read(destination.join("existing"))?, b"retained");
            fs::write(&migration.backup, b"changed backup")?;
            assert!(
                restore_snapshot_at(&root, &parent.join("not-created"), &preview.snapshot_blake3)
                    .is_err()
            );
            assert!(!parent.join("not-created").exists());
            assert_eq!(fs::read(&migration.backup)?, b"changed backup");
            Ok(())
        }

        #[test]
        fn core_location_migration_preserves_wal_unknown_rows_and_fences_old_writes() -> Result<()>
        {
            let root = tempfile::tempdir()?;
            let expected = root.path().join("state").join(STORE_FILE_NAME);
            assert_eq!(formal_store_path_at(root.path())?, expected);
            assert_eq!(fs::read_dir(root.path())?.count(), 0);
            let paths = seed(root.path())?;
            assert_eq!(formal_store_path_at(root.path())?, paths.legacy);

            // Holding a connection preserves committed WAL contents and supplies a pre-cutover writer.
            let old = StorePathBinding::new(&paths.legacy)?
                .open(true, false)?
                .unwrap();
            old.pragma_update(None, "wal_autocheckpoint", 0)?;
            crate::mfb_sqlite_store::upsert_blob(
                &old,
                crate::mfb_sqlite_store::NS_PROCESSED,
                "second",
                1,
                None,
                b"committed WAL",
                3,
            )?;
            assert!(paths.legacy.with_extension("sqlite-wal").metadata()?.len() > 0);
            let result = migrate_at(root.path())?;
            assert!(!result.recovered);
            assert_eq!(formal_store_path_at(root.path())?, expected);
            assert!(schema_version(&old).is_err());
            assert!(
                old.execute("UPDATE media_entries SET private=x'00'", [])
                    .is_err()
            );
            assert!(old.execute("DELETE FROM blob_store", []).is_err());
            let output = snapshot(&result.destination)?;
            let backup = snapshot(&result.backup)?;
            for database in [&output, &backup] {
                assert_eq!(
                    crate::mfb_sqlite_store::read_blob(
                        database,
                        crate::mfb_sqlite_store::NS_PROCESSED,
                        "second",
                        1
                    )?,
                    Some(b"committed WAL".to_vec())
                );
                assert_eq!(
                    crate::mfb_sqlite_store::read_blob(database, "unknown-state", "first", 1)?,
                    Some(b"unknown retained data".to_vec())
                );
                assert_eq!(
                    database.query_row(
                        "SELECT private FROM media_entries WHERE id=42",
                        [],
                        |row| row.get::<_, Vec<u8>>(0)
                    )?,
                    b"record"
                );
                assert_eq!(
                    database.query_row(
                        "SELECT private FROM hidden_rowid WHERE rowid=101",
                        [],
                        |row| row.get::<_, String>(0)
                    )?,
                    "two"
                );
                assert_eq!(
                    database
                        .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?,
                    9
                );
            }
            assert!(migrate_at(root.path())?.recovered);
            drop((output, backup));
            fs::rename(
                &paths.destination,
                paths.state_directory.join("saved.sqlite"),
            )?;
            assert!(formal_store_path_at(root.path()).is_err());
            assert!(!paths.destination.exists());
            Ok(())
        }

        #[test]
        fn core_location_migration_recovers_after_rollback_or_committed_fence() -> Result<()> {
            for commit_fence in [false, true] {
                let root = tempfile::tempdir()?;
                let paths = seed(root.path())?;
                private_directory(&paths.state_directory)?;
                let mut legacy = StorePathBinding::new(&paths.legacy)?
                    .open(true, false)?
                    .unwrap();
                let tx = legacy.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let record = prepare(&paths, &tx, file_id(&paths.legacy)?, inspect_database(&tx)?)?;
                fence_legacy(&tx, &record)?;
                if commit_fence {
                    tx.commit()?;
                    assert!(formal_store_path_at(root.path()).is_err());
                } else {
                    tx.rollback()?;
                    assert_eq!(formal_store_path_at(root.path())?, paths.legacy);
                    crate::mfb_sqlite_store::upsert_blob(
                        &legacy,
                        "unknown-state",
                        "second",
                        1,
                        None,
                        b"after rollback",
                        2,
                    )?;
                }
                let backup = paths.backup_directory(record.id).join(BACKUP);
                let before = fs::read(&backup)?;
                let result = migrate_at(root.path())?;
                assert!(result.recovered);
                assert_eq!(formal_store_path_at(root.path())?, paths.destination);
                let output = snapshot(&result.destination)?;
                assert_eq!(
                    crate::mfb_sqlite_store::read_blob(&output, "unknown-state", "second", 1)?,
                    (!commit_fence).then(|| b"after rollback".to_vec())
                );
                assert_eq!(fs::read(&backup)?, before);
                assert_eq!(result.backup == backup, commit_fence);
            }
            Ok(())
        }

        #[test]
        fn core_location_migration_refuses_unknown_split_brain_without_mutation() -> Result<()> {
            let root = tempfile::tempdir()?;
            let paths = seed(root.path())?;
            private_directory(&paths.state_directory)?;
            fs::write(&paths.destination, b"unowned destination")?;
            let before = fs::read(&paths.legacy)?;
            assert!(formal_store_path_at(root.path()).is_err());
            assert!(migrate_at(root.path()).is_err());
            assert_eq!(fs::read(&paths.destination)?, b"unowned destination");
            assert_eq!(fs::read(&paths.legacy)?, before);
            Ok(())
        }

        #[test]
        fn relocated_core_survives_loss_of_its_managed_directories() -> Result<()> {
            let root = tempfile::tempdir()?;
            let held = tempfile::tempdir()?;
            let paths = seed(root.path())?;
            let migration = migrate_at(root.path())?;
            let receipt = fs::read(&paths.root_receipt)?;
            assert_eq!(receipt, fs::read(paths.state_directory.join(ACTIVE))?);
            assert!(!root.path().join(super::super::INITIAL_AUTHORITY).exists());

            // Emulate an installation migrated before the independent receipt existed.
            fs::remove_file(&paths.root_receipt)?;
            assert_eq!(formal_store_path_at(root.path())?, paths.destination);
            assert!(!paths.root_receipt.exists());
            assert_eq!(
                super::super::resolve(root.path(), true)?.path,
                paths.destination
            );
            assert_eq!(fs::read(&paths.root_receipt)?, receipt);
            let active = paths.state_directory.join(ACTIVE);
            fs::remove_file(&active)?;
            assert!(formal_store_path_at(root.path()).is_err());
            assert!(migrate_at(root.path())?.recovered);
            assert_eq!(fs::read(&active)?, receipt);

            let backup = fs::read(migration.backup)?;
            for dir in ["state", "cache"] {
                fs::rename(root.path().join(dir), held.path().join(dir))?;
            }
            assert!(
                formal_store_path_at(root.path())
                    .unwrap_err()
                    .is::<super::super::MissingCoreDatabase>()
            );
            assert!(super::super::resolve(root.path(), true).is_err());
            assert!(migrate_at(root.path()).is_err());
            assert!(!paths.state_directory.exists() && !paths.legacy.exists());
            assert_eq!(fs::read(&paths.root_receipt)?, receipt);
            let retained = snapshot(&held.path().join("state").join(STORE_FILE_NAME))?;
            assert_eq!(
                super::super::check_core_backup_origin(root.path(), &retained)?,
                super::super::CoreBackupOrigin::MatchedRootRecord,
            );
            let other = tempfile::tempdir()?;
            let other_paths = seed(other.path())?;
            let unrelated = snapshot(&other_paths.legacy)?;
            assert!(super::super::check_core_backup_origin(root.path(), &unrelated).is_err());
            drop(retained);
            for dir in ["cache", "state"] {
                fs::rename(held.path().join(dir), root.path().join(dir))?;
            }
            assert_eq!(formal_store_path_at(root.path())?, paths.destination);
            assert_eq!(fs::read(migrate_at(root.path())?.backup)?, backup);
            Ok(())
        }

        #[test]
        fn activated_core_requires_matching_prepared_record_before_maintenance() -> Result<()> {
            let root = tempfile::tempdir()?;
            let paths = seed(root.path())?;
            migrate_at(root.path())?;
            let conn = snapshot(&paths.destination)?;
            let before = fs::read(&paths.destination)?;
            verify_formal_store_connection(root.path(), &paths.destination, &conn)?;

            let prepared = paths.state_directory.join(PENDING);
            let hold = paths.state_directory.join("held-prepared.json");
            fs::rename(&prepared, &hold)?;
            assert!(formal_store_path_at(root.path()).is_err());
            assert!(
                verify_formal_store_connection(root.path(), &paths.destination, &conn).is_err()
            );
            assert!(migrate_at(root.path()).is_err());
            let mut conflicting = read_record(&hold)?.unwrap();
            conflicting.id ^= 1;
            if conflicting.id == 0 {
                conflicting.id = 2;
            }
            write_record(&prepared, &conflicting)?;
            assert!(formal_store_path_at(root.path()).is_err());
            assert!(
                verify_formal_store_connection(root.path(), &paths.destination, &conn).is_err()
            );
            assert!(migrate_at(root.path()).is_err());
            assert_eq!(fs::read(&paths.destination)?, before);
            Ok(())
        }

        #[test]
        fn detached_relocated_core_cannot_become_fresh_authority() -> Result<()> {
            let old = tempfile::tempdir()?;
            let paths = seed(old.path())?;
            let legacy = snapshot(&paths.legacy)?;
            validate_opened(&legacy, None)?;
            assert!(validate_opened(&legacy, Some(1)).is_err());
            drop(legacy);
            migrate_at(old.path())?;

            let fresh = tempfile::tempdir()?;
            let fresh_path = formal_store_path_at(fresh.path())?;
            create_private_state_directory(fresh_path.parent().unwrap())?;
            let uninitialized = Connection::open(&fresh_path)?;
            validate_opened(&uninitialized, None)?;
            drop(uninitialized);
            fs::copy(&paths.destination, &fresh_path)?;
            let before = fs::read(&fresh_path)?;
            let detached = snapshot(&fresh_path)?;
            assert!(validate_opened(&detached, None).is_err());
            assert!(verify_formal_store_connection(fresh.path(), &fresh_path, &detached).is_err());
            assert_eq!(fs::read(&fresh_path)?, before);
            Ok(())
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
use migration::migrate_at;

pub(super) fn create_private_state_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => crate::io_utils::sync_parent_directory(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    require_private_state_directory(path)
}

pub(super) fn require_private_state_directory(path: &Path) -> Result<()> {
    let metadata = StoreFileIdentity::inspect_metadata(path, true)?
        .context("Core state directory disappeared")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid does not access memory.
        let owner = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == owner && metadata.mode().trailing_zeros() >= 6,
            "Core state directory must be owned by and private to this user"
        );
    }
    #[cfg(not(unix))]
    let _ = metadata;
    Ok(())
}
