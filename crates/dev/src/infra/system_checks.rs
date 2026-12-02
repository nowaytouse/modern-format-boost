//! System resource checks (disk, memory, CPU).
//! Mirrors `check_system_resources()` from drag_and_drop_processor.py.

#![allow(dead_code)]

#[cfg(target_os = "linux")]
use crate::infra::hardening::parse_kb_token;
use anyhow::Context;
#[cfg(unix)]
use anyhow::anyhow;
use anyhow::{Result, bail};
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::thread;

#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::Read;

#[derive(Debug, Clone, Default)]
pub struct SystemResources {
    pub disk_free_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub memory_percent: Option<f64>,
    pub cpu_percent: Option<f64>,
}

/// Standard launcher disk admission threshold, including its existing two GiB of headroom.
pub fn minimum_free_disk_bytes(selected_media_bytes: u64) -> Result<u64> {
    selected_media_bytes
        .checked_add(2 * 1024 * 1024 * 1024)
        .ok_or_else(|| anyhow::anyhow!("batch resource byte requirement overflow"))
}

/// Each active destination belongs to the filesystem of its nearest existing directory.
pub fn volume_minimums(
    demands: impl IntoIterator<Item = (u64, u64)>,
) -> Result<std::collections::BTreeMap<u64, u64>> {
    let mut minimums = std::collections::BTreeMap::new();
    for (device, bytes) in demands {
        let minimum = minimums
            .entry(device)
            .or_insert(minimum_free_disk_bytes(0)?);
        *minimum = minimum.checked_add(bytes).ok_or_else(|| {
            anyhow::anyhow!("destination volume resource byte requirement overflow")
        })?;
    }
    Ok(minimums)
}

/// A zero-worker directory can still sync non-media into an existing adjacent output.
pub fn needs_destination_gate(selected: bool, input: &Path, output: Option<&Path>) -> Result<bool> {
    if selected {
        return Ok(true);
    }
    let Some(output) = output else {
        return Ok(false);
    };
    if !std::fs::metadata(input)?.is_dir() {
        return Ok(false);
    }
    Ok(output_resource_check_dir(output)? == output)
}

pub fn output_resource_check_dir(output: &Path) -> Result<std::path::PathBuf> {
    let mut candidate = output;
    loop {
        if candidate.as_os_str().is_empty() {
            candidate = Path::new(".");
        }
        match std::fs::symlink_metadata(candidate) {
            Ok(_) => {
                let metadata = std::fs::metadata(candidate).with_context(|| {
                    format!("resolve output resource directory {}", candidate.display())
                })?;
                anyhow::ensure!(
                    metadata.is_dir(),
                    "output resource path is not a directory: {}",
                    candidate.display()
                );
                return Ok(candidate.to_path_buf());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                candidate = candidate.parent().with_context(|| {
                    format!("no existing directory for output {}", output.display())
                })?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspect output resource path {}", candidate.display())
                });
            }
        }
    }
}

/// Bind the capacity measurement to the directory's filesystem identity.
#[cfg(unix)]
pub fn volume_capacity(directory: &Path) -> Result<(u64, u64)> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory)
    {
        Ok(file) => file,
        // A writable/searchable parent need not be listable. The path-based
        // probe can still report capacity; reject a changed filesystem.
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let before = std::fs::symlink_metadata(directory)?;
            anyhow::ensure!(before.is_dir(), "capacity path is not a directory");
            let free = get_disk_free_space(directory)?;
            let after = std::fs::symlink_metadata(directory)?;
            anyhow::ensure!(
                after.is_dir() && (after.dev(), after.ino()) == (before.dev(), before.ino()),
                "destination volume changed during capacity check"
            );
            return Ok((before.dev(), free));
        }
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_dir(), "capacity path is not a directory");
    let device = metadata.dev();
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok((device, statvfs_available_bytes(&stat)?))
}

#[cfg(not(unix))]
pub fn volume_capacity(_directory: &Path) -> Result<(u64, u64)> {
    bail!("destination volume capacity is unsupported on this platform")
}

#[cfg(unix)]
pub fn volume_identity(directory: &Path) -> Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(directory)?;
    anyhow::ensure!(metadata.is_dir(), "capacity path is not a directory");
    Ok(metadata.dev())
}

#[cfg(not(unix))]
pub fn volume_identity(_directory: &Path) -> Result<u64> {
    bail!("destination volume identity is unsupported on this platform")
}

pub fn check_destination_volumes(demands: &[(std::path::PathBuf, u64)]) -> Result<()> {
    use std::collections::BTreeMap;

    let mut directories = BTreeMap::new();
    let mut bound = Vec::with_capacity(demands.len());
    for (directory, bytes) in demands {
        let device = volume_identity(directory)
            .with_context(|| format!("identify destination volume {}", directory.display()))?;
        directories.entry(device).or_insert(directory);
        bound.push((device, *bytes));
    }
    for (device, minimum) in volume_minimums(bound)? {
        let directory = directories[&device];
        let (observed, free) = volume_capacity(directory)
            .with_context(|| format!("measure destination volume {}", directory.display()))?;
        anyhow::ensure!(
            observed == device,
            "destination volume changed at {}",
            directory.display()
        );
        require_disk_capacity(directory, free, minimum)?;
    }
    if !demands.is_empty() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        refresh_sysinfo_snapshot(&mut SystemResources::default(), sysinfo::System::new())?;
    }
    Ok(())
}

pub fn check_system_resources(
    check_dir: &Path,
    minimum_free_bytes: u64,
) -> Result<SystemResources> {
    let mut resources = SystemResources::default();

    // Disk check via statvfs
    let free = get_disk_free_space(check_dir)?;
    resources.disk_free_bytes = Some(free);

    require_disk_capacity(check_dir, free, minimum_free_bytes)?;

    // Memory/CPU via sysinfo (macOS + Linux)
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        refresh_sysinfo_snapshot(&mut resources, sysinfo::System::new())?;
    }

    Ok(resources)
}

pub fn require_disk_capacity(check_dir: &Path, free: u64, minimum_free_bytes: u64) -> Result<()> {
    if free < minimum_free_bytes {
        bail!(
            "Insufficient disk space on {}: available {free} bytes, required {minimum_free_bytes} bytes",
            check_dir.display()
        );
    }
    Ok(())
}

/// Non-failing resource snapshot for Rich runtime dashboard.
#[must_use]
pub fn probe_system_snapshot(check_dir: &Path) -> SystemResources {
    let mut resources = SystemResources::default();
    match get_disk_free_space(check_dir) {
        Ok(free) => {
            resources.disk_free_bytes = Some(free);
        }
        Err(err) => eprintln!(
            "[SYSTEM] disk probe failed ({}): {err}",
            check_dir.display()
        ),
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Err(error) = refresh_sysinfo_snapshot(&mut resources, sysinfo::System::new()) {
        eprintln!("[SYSTEM] CPU/memory probe failed: {error:#}");
    }
    resources
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn refresh_sysinfo_snapshot(
    resources: &mut SystemResources,
    system: std::result::Result<sysinfo::System, sysinfo::Error>,
) -> Result<()> {
    let mut system = system.context("initialize system resource monitoring")?;
    system.refresh_cpu_usage();
    thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    system.refresh_cpu_usage();
    system.refresh_memory();
    let total = system.total_memory();
    anyhow::ensure!(
        total > 0,
        "system resource probe returned zero total memory"
    );
    resources.memory_percent = Some((system.used_memory() as f64 / total as f64) * 100.0);
    resources.cpu_percent = Some(f64::from(system.global_cpu_usage()));
    Ok(())
}

/// Read currently available bytes on the filesystem containing an existing path.
/// This is a snapshot, not a capacity reservation or an estimate of required space.
///
/// # Errors
/// Rejects invalid paths, failed filesystem probes, overflow, and unsupported platforms.
#[cfg(unix)]
pub fn get_disk_free_space(path: &Path) -> Result<u64> {
    let path_cstr = disk_probe_path(path)?;

    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        let ret = libc::statvfs(path_cstr.as_ptr(), &mut stat);
        if ret != 0 {
            let error = std::io::Error::last_os_error();
            return Err(
                anyhow!(error).context(format!("read available disk bytes for {}", path.display()))
            );
        }
        statvfs_available_bytes(&stat)
    }
}

/// # Errors
/// Disk capacity snapshots are not supported on this platform.
#[cfg(not(unix))]
pub fn get_disk_free_space(_path: &Path) -> Result<u64> {
    bail!("available disk-byte snapshots are unsupported on this platform")
}

#[cfg(unix)]
fn disk_probe_path(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|error| anyhow!("invalid disk probe path: {error}"))
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // libc field widths vary across supported platforms.
fn statvfs_available_bytes(stat: &libc::statvfs) -> Result<u64> {
    anyhow::ensure!(
        stat.f_frsize > 0,
        "statvfs returned an invalid zero fragment size"
    );
    available_byte_product(stat.f_bavail as u64, stat.f_frsize as u64)
}

#[cfg(unix)]
fn available_byte_product(blocks: u64, fragment_bytes: u64) -> Result<u64> {
    blocks
        .checked_mul(fragment_bytes)
        .ok_or_else(|| anyhow!("statvfs available-byte count overflow"))
}

#[cfg(target_os = "linux")]
fn get_memory_percent_cached() -> Result<f64> {
    let mut meminfo = String::new();
    File::open("/proc/meminfo")?.read_to_string(&mut meminfo)?;
    let mut total_kb: u64 = 0;
    let mut available_kb: u64 = 0;

    for line in meminfo.lines() {
        if line.starts_with("MemTotal:") {
            total_kb = parse_kb_token(line).unwrap_or_else(|| {
                eprintln!("[SYSTEM] MemTotal parse failed in {line}");
                1
            });
        } else if line.starts_with("MemAvailable:") {
            available_kb = match parse_kb_token(line) {
                Some(v) => v,
                None => {
                    eprintln!("[SYSTEM] MemAvailable parse failed in {line}");
                    0
                }
            };
        }
    }

    if total_kb > 0 && available_kb > 0 {
        Ok(((total_kb - available_kb) as f64 / total_kb as f64) * 100.0)
    } else {
        Ok(0.0)
    }
}

#[cfg(target_os = "macos")]
fn get_memory_percent_cached() -> Result<f64> {
    Ok(0.0)
}

#[cfg(target_os = "linux")]
fn get_cpu_percent_cached() -> Result<f64> {
    let mut stat = String::new();
    File::open("/proc/stat")?.read_to_string(&mut stat)?;
    if let Some(line) = stat.lines().next() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 5 {
            let user = parse_cpu_field(parts[1], "user")?;
            let nice = parse_cpu_field(parts[2], "nice")?;
            let system = parse_cpu_field(parts[3], "system")?;
            let idle = parse_cpu_field(parts[4], "idle")?;
            let total = user + nice + system + idle;
            if total > 0 {
                return Ok(((user + nice + system) as f64 / total as f64) * 100.0);
            }
        }
    }
    Ok(0.0)
}

fn parse_cpu_field(raw: &str, label: &str) -> Result<u64> {
    match raw.parse::<u64>() {
        Ok(v) => Ok(v),
        Err(err) => {
            eprintln!("[SYSTEM] /proc/stat {label} parse failed for {raw:?}: {err}");
            Ok(0)
        }
    }
}

#[cfg(target_os = "macos")]
fn get_cpu_percent_cached() -> Result<f64> {
    Ok(0.0)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        available_byte_product, disk_probe_path, get_disk_free_space, statvfs_available_bytes,
    };
    use std::path::Path;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn resource_initialization_failure_preserves_unknown_metrics_and_error() {
        let mut resources = super::SystemResources::default();
        let error =
            super::refresh_sysinfo_snapshot(&mut resources, Err(sysinfo::Error::Unsupported))
                .expect_err("an unavailable system probe must not invent measurements");
        assert!(
            error
                .to_string()
                .contains("initialize system resource monitoring")
        );
        assert!(error.downcast_ref::<sysinfo::Error>().is_some());
        assert_eq!(resources.cpu_percent, None);
        assert_eq!(resources.memory_percent, None);
        assert_eq!(resources.disk_free_bytes, None);
        assert_eq!(resources.disk_total_bytes, None);
    }

    #[test]
    fn volume_minimums_group_only_writes_and_preserve_capacity_boundaries() -> anyhow::Result<()> {
        use super::{minimum_free_disk_bytes, require_disk_capacity, volume_minimums};
        let allowance = minimum_free_disk_bytes(0)?;
        let separate = volume_minimums([(11, 80), (22, 20)])?;
        assert_eq!(separate[&11], allowance + 80);
        assert_eq!(separate[&22], allowance + 20);
        let joined = volume_minimums([(11, 80), (11, 20), (22, 0)])?;
        assert_eq!(joined[&11], allowance + 100);
        assert_eq!(joined[&22], allowance);
        assert!(
            require_disk_capacity(Path::new("synthetic"), allowance + 80, separate[&11]).is_ok()
        );
        assert!(
            require_disk_capacity(Path::new("synthetic"), allowance + 79, separate[&11]).is_err()
        );
        assert!(volume_minimums([(11, u64::MAX - allowance), (11, 1)]).is_err());
        assert_eq!(
            volume_minimums([(11, u64::MAX - allowance), (22, 1)])?[&11],
            u64::MAX
        );
        assert!(volume_minimums([])?.is_empty());
        Ok(())
    }

    #[test]
    fn volume_capacity_identity_agrees_for_an_existing_directory_and_child() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let child = temp.path().join("child");
        std::fs::create_dir(&child)?;
        let (device, _) = super::volume_capacity(&child)?;
        assert_eq!(super::volume_identity(temp.path())?, device);
        assert_eq!(super::volume_identity(&child)?, device);
        assert!(super::volume_capacity(&temp.path().join("missing")).is_err());
        Ok(())
    }

    #[test]
    fn volume_capacity_refuses_fifo_and_replaced_directory_link() -> anyhow::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let fifo = root.path().join("not-a-directory");
        let path = disk_probe_path(&fifo)?;
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert!(super::volume_capacity(&fifo).is_err());
        assert!(super::volume_identity(&fifo).is_err());
        let replaced = root.path().join("link");
        symlink(root.path(), &replaced)?;
        assert!(super::volume_capacity(&replaced).is_err());
        assert!(super::volume_identity(&replaced).is_err());
        Ok(())
    }

    #[test]
    fn disk_free_space_uses_statvfs_fragment_size() {
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        stat.f_bavail = 3;
        stat.f_frsize = 1024;
        stat.f_bsize = 4096;
        assert_eq!(statvfs_available_bytes(&stat).unwrap(), 3072);
        stat.f_bavail = 0;
        assert_eq!(statvfs_available_bytes(&stat).unwrap(), 0);
        stat.f_frsize = 0;
        assert!(statvfs_available_bytes(&stat).is_err());
    }

    #[test]
    fn disk_free_space_rejects_available_byte_overflow() {
        assert!(available_byte_product(u64::MAX, 2).is_err());
        assert_eq!(available_byte_product(u64::MAX, 1).unwrap(), u64::MAX);
    }

    #[test]
    fn disk_free_space_keeps_native_path_bytes_and_rejects_nul() {
        use std::os::unix::ffi::OsStringExt;

        let bytes = vec![b's', 0xff, b'\n'];
        let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(bytes.clone()));
        assert_eq!(disk_probe_path(&path).unwrap().as_bytes(), bytes);
        assert!(get_disk_free_space(Path::new("synthetic\0path")).is_err());
    }

    #[test]
    fn disk_free_space_reports_missing_paths_without_creating_them() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("not-created");
        let error = get_disk_free_space(&missing).unwrap_err();
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(!missing.exists());
        let snapshot = super::probe_system_snapshot(&missing);
        assert_eq!(snapshot.disk_free_bytes, None);
        assert_eq!(snapshot.disk_total_bytes, None);
    }
}

#[cfg(all(test, not(unix)))]
mod tests {
    #[test]
    fn disk_free_space_is_explicitly_unsupported() {
        assert!(super::get_disk_free_space(std::path::Path::new("synthetic")).is_err());
    }
}
