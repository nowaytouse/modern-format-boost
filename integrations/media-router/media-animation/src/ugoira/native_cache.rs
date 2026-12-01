//! Reuse only encoder settings proved equivalent for the audited dependency.
use super::{EncodingScope, Identity, budget, identity};
use crate::util;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Instant,
};

pub(crate) const POLICY: &str = "gifski_1.34.0_motion100_lossy100_fastfalse_q93_95_q96_99_v1";
pub(crate) const MAX_BYTES: u64 = 128 * 1024 * 1024;

pub(crate) fn equivalent_quality(quality: u8) -> Option<u8> {
    // gifski 1.34.0: color quality and dithering have saturated here, and
    // background retention uses the same integer bucket. Q100 is distinct.
    match quality {
        93..=95 => Some(93),
        96..=99 => Some(96),
        _ => None,
    }
}

fn dependency_version() -> &'static str {
    let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"));
    lock.split("[[package]]")
        .find_map(|package| {
            let lines: Vec<_> = package.lines().map(str::trim).collect();
            if !lines.contains(&"name = \"gifski\"") {
                return None;
            }
            lines
                .iter()
                .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        })
        .unwrap_or("unknown")
}

fn audited_dependency(lock: &str) -> bool {
    let mut packages = lock.split("[[package]]").filter(|package| {
        package
            .lines()
            .any(|line| line.trim() == "name = \"gifski\"")
    });
    let Some(package) = packages.next() else {
        return false;
    };
    if packages.next().is_some() {
        return false;
    }
    let lines: Vec<_> = package.lines().map(str::trim).collect();
    [
        "version = \"1.34.0\"",
        "source = \"registry+https://github.com/rust-lang/crates.io-index\"",
        "checksum = \"c246c795a61d4a2476fb1c8ab70bedfaa825c734882adc40e117fc837df81190\"",
    ]
    .iter()
    .all(|expected| lines.contains(expected))
}

fn dependency_audited() -> bool {
    audited_dependency(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../Cargo.lock"
    )))
}

struct Output {
    path: PathBuf,
    identity: Identity,
    hash: String,
}

pub(super) struct Cache {
    enabled: bool,
    outputs: HashMap<(u8, String), Output>,
    retained: u64,
    encoded: usize,
    reused: usize,
}

impl Cache {
    pub(super) fn new(unlimited: bool) -> Self {
        Self {
            enabled: unlimited && dependency_audited(),
            outputs: HashMap::new(),
            retained: 0,
            encoded: 0,
            reused: 0,
        }
    }

    pub(super) fn report(&self) -> Value {
        json!({"policy":POLICY,"dependency_version":dependency_version(),"dependency_audited":dependency_audited(),"enabled":self.enabled,"encoded":self.encoded,"reused":self.reused,"max_bytes":MAX_BYTES,"retained_bytes":self.retained})
    }

    pub(super) fn encode<F>(
        &mut self,
        quality: u8,
        effort: &str,
        path: &Path,
        deadline: Option<Instant>,
        scope: &mut EncodingScope,
        encode: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        budget::remaining(deadline, "native encoding cache")?;
        let key = self
            .enabled
            .then(|| equivalent_quality(quality))
            .flatten()
            .map(|q| (q, effort.to_owned()));
        if let Some(cached) = key.as_ref().and_then(|key| self.outputs.get(key)) {
            copy_checked(&cached.path, path, &cached.identity, &cached.hash, deadline)?;
            *scope = EncodingScope::CachedEquivalentNative;
            self.reused += 1;
            return Ok(());
        }
        self.encoded += 1;
        encode()?;
        let Some(key) = key else { return Ok(()) };
        let id = identity(path)?;
        if id.length > MAX_BYTES.saturating_sub(self.retained) {
            return Ok(());
        }
        let hash = util::sha256(path)?;
        let cached = path
            .parent()
            .context("Missing candidate directory")?
            .join(format!("native-equivalent-{}-{}.gif", key.0, key.1));
        copy_checked(path, &cached, &id, &hash, deadline)?;
        let cached_id = identity(&cached)?;
        self.retained += cached_id.length;
        self.outputs.insert(
            key,
            Output {
                path: cached,
                identity: cached_id,
                hash,
            },
        );
        Ok(())
    }
}

fn copy_checked(
    source: &Path,
    target: &Path,
    expected: &Identity,
    hash: &str,
    deadline: Option<Instant>,
) -> Result<()> {
    ensure!(
        identity(source)? == *expected && util::sha256(source)? == hash,
        "Native encoding cache changed"
    );
    let mut input = crate::platform::open_read_nofollow(source)?;
    let mut output = File::options().write(true).create_new(true).open(target)?;
    let result = (|| -> Result<()> {
        let mut buffer = [0; 64 * 1024];
        let mut count = 0u64;
        loop {
            budget::remaining(deadline, "native encoding cache copy")?;
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            count = count
                .checked_add(n as u64)
                .context("Native cache length overflow")?;
            ensure!(count <= expected.length, "Native encoding cache grew");
            output.write_all(&buffer[..n])?;
        }
        output.flush()?;
        ensure!(
            count == expected.length
                && identity(source)? == *expected
                && util::sha256(source)? == hash
                && util::sha256(target)? == hash,
            "Native encoding cache copy differs"
        );
        Ok(())
    })();
    drop(output);
    if result.is_err() {
        fs::remove_file(target).context("Cannot remove incomplete native cache copy")?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{Cache, EncodingScope, audited_dependency, equivalent_quality};
    use anyhow::{Context, Result};
    use std::fs;
    #[test]
    fn dependency_changes_disable_setting_equivalence_until_audited() {
        let lock = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.lock"));
        assert!(audited_dependency(lock));
        assert!(!audited_dependency(&lock.replace(
            "c246c795a61d4a2476fb1c8ab70bedfaa825c734882adc40e117fc837df81190",
            "other"
        )));
        assert!(!audited_dependency(&format!(
            "{lock}\n[[package]]\nname = \"gifski\"\nversion = \"1.34.0\""
        )));
    }
    #[test]
    fn equivalent_native_settings_reuse_exact_bytes_and_reject_mutation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cache = Cache::new(true);
        // Explicitly test the audited policy even when a future lock disables reuse.
        cache.enabled = true;
        let mut scope = EncodingScope::SingleCandidate;
        let first = root.path().join("first.gif");
        cache.encode(94, "normal", &first, None, &mut scope, || {
            fs::write(&first, b"verified fixture bytes")?;
            Ok(())
        })?;
        let second = root.path().join("second.gif");
        cache.encode(95, "normal", &second, None, &mut scope, || {
            anyhow::bail!("equivalent settings encoded twice")
        })?;
        assert!(matches!(scope, EncodingScope::CachedEquivalentNative));
        assert_eq!(fs::read(&first)?, fs::read(&second)?);
        assert_eq!(cache.report()["reused"], 1);
        let output = cache
            .outputs
            .values()
            .next()
            .context("Missing cache output")?;
        fs::write(&output.path, b"changed")?;
        assert!(
            cache
                .encode(
                    93,
                    "normal",
                    &root.path().join("third.gif"),
                    None,
                    &mut scope,
                    || Ok(())
                )
                .is_err()
        );
        assert_eq!(equivalent_quality(100), None);
        assert_ne!(equivalent_quality(95), equivalent_quality(96));
        Ok(())
    }
}
