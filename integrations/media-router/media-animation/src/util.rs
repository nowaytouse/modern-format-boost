use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fmt::{Display, Formatter},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(bytes.len() * 2);
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        result.push(char::from(DIGITS[usize::from(byte >> 4)]));
        result.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    result
}

pub(crate) fn sha256(path: &Path) -> Result<String> {
    let mut source = crate::platform::open_read_nofollow(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let size = source.read(&mut buffer)?;
        if size == 0 {
            return Ok(hex(digest.finalize().as_ref()));
        }
        digest.update(&buffer[..size]);
    }
}

pub(crate) fn publish_noclobber(source: &Path, output: &Path) -> Result<()> {
    // Staging and publication use the same volume. Linking fails atomically
    // when another operation has already created the destination.
    crate::platform::sync_before_publish(source)?;
    fs::hard_link(source, output).context("Could not publish output without overwriting a file")
}

pub(crate) fn private_tempdir(parent: Option<&Path>, prefix: &str) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let directory = match parent {
        Some(parent) => builder.tempdir_in(parent),
        None => builder.tempdir(),
    }?;
    Ok(directory)
}

pub(crate) fn codec_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |count| count.get().min(4))
}

pub(crate) fn executable(name: &str) -> Result<PathBuf> {
    let mut filename = OsString::from(name);
    filename.push(std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(&filename))
        .filter(|path| fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
        .find_map(|path| path.canonicalize().ok())
        .with_context(|| format!("{name} is unavailable"))
}

#[derive(Debug)]
pub(crate) enum ToolFailure {
    TimedOut,
}

impl Display for ToolFailure {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("Local codec exceeded its time limit")
    }
}

impl std::error::Error for ToolFailure {}

pub(crate) fn run_optional(command: &mut Command, timeout: Option<Duration>) -> Result<ExitStatus> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn().context("Could not start local codec")?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if timeout.is_none_or(|limit| started.elapsed() < limit) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            situation => {
                drop(child.kill());
                drop(child.wait());
                situation.context("Could not inspect local codec process")?;
                return Err(ToolFailure::TimedOut.into());
            }
        }
    }
}

pub(crate) fn run_checked_optional(command: &mut Command, timeout: Option<Duration>) -> Result<()> {
    let status = run_optional(command, timeout)?;
    ensure!(status.success(), "Local codec failed with {status}");
    Ok(())
}
