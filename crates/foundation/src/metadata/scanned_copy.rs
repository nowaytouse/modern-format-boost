use super::{copy_observed_file_to_stage, verify_exact_metadata_copy};
use crate::pipeline::verification::FinalInputObservation;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Seek};
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;

/// An adjacent output directory held open throughout the scanned copy pass.
pub struct ScannedCopyRoot {
    path: PathBuf,
    directory: File,
}

fn open_directory(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    return crate::io_utils::open_directory_nofollow(path);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        let directory = fs::OpenOptions::new()
            .access_mode(0x80 | 0x100) // FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES
            .share_mode(3) // FILE_SHARE_READ | FILE_SHARE_WRITE, holds directory in place
            .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS | OPEN_REPARSE_POINT
            .open(path)?;
        let meta = directory.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("copy parent must be a real directory"));
        }
        Ok(directory)
    }
    #[cfg(not(any(unix, windows)))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cannot bind copy directory",
    ))
}

fn same_identity(left: &File, right: &fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    return crate::io_utils::check_open_file_identity(&left.metadata()?, right);
    #[cfg(windows)]
    {
        use crate::io_utils::windows_file_identity;
        if windows_file_identity(&left.metadata()?)? == windows_file_identity(right)? {
            return Ok(());
        }
        Err(io::Error::other("filesystem entry was replaced"))
    }
    #[cfg(not(any(unix, windows)))]
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cannot bind copy identity",
    ))
}

impl ScannedCopyRoot {
    /// # Errors
    /// Requires an existing, non-linked output directory.
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            directory: open_directory(path)?,
            path: path.to_owned(),
        })
    }

    /// Returns true for a newly published file, false for an exact existing copy.
    /// # Errors
    /// Refuses changed files, conflicting destinations and changed parent directories.
    pub fn publish(&self, relative: &Path, source: &FinalInputObservation) -> io::Result<bool> {
        if relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe scanned copy path",
            ));
        }
        let name = relative
            .file_name()
            .ok_or_else(|| io::Error::other("copy path has no file name"))?;
        let parent = self.parent(
            relative
                .parent()
                .ok_or_else(|| io::Error::other("copy path has no parent"))?,
            true,
        )?;
        let destination = self.path.join(relative);
        let verify_existing = || -> io::Result<bool> {
            parent.verify()?;
            let existing = FinalInputObservation::capture(&destination)?;
            if existing.blake3() != source.blake3() {
                return Err(io::Error::other(format!(
                    "existing copy differs from scanned source: {}",
                    destination.display()
                )));
            }
            verify_exact_metadata_copy(source.path(), &destination)?;
            source.verify_unchanged()?;
            existing.verify_unchanged()?;
            #[cfg(unix)]
            existing.verify_open_file(&crate::io_utils::open_entry_nofollow(
                &parent.directory,
                name,
                false,
            )?)?;
            parent.verify()?;
            Ok(false)
        };
        match fs::symlink_metadata(&destination) {
            Ok(_) => return verify_existing(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut stage = parent.stage()?;
        copy_observed_file_to_stage(source, &mut stage.file)?;
        stage.file.as_file_mut().rewind()?;
        let mut hash = blake3::Hasher::new();
        io::copy(stage.file.as_file_mut(), &mut hash)?;
        if hash.finalize().to_hex().as_str() != source.blake3() {
            return Err(io::Error::other("staged copy differs from scanned source"));
        }
        verify_exact_metadata_copy(source.path(), stage.file.path())?;
        source.verify_unchanged()?;
        stage.file.as_file().sync_all()?;
        match stage.publish(name) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => verify_existing(),
            Err(e) => Err(e),
        }
    }

    /// Restore the scan-time dates on an existing output directory. A worker
    /// that retained the original might not have created a directory here.
    /// # Errors
    /// Refuses links, a changed root, or a failed timestamp update.
    pub fn restore_directory_times(
        &self,
        relative: &Path,
        times: fs::FileTimes,
    ) -> io::Result<bool> {
        let parent = match self.parent(relative, false) {
            Ok(parent) => parent,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                same_identity(&self.directory, &open_directory(&self.path)?.metadata()?)?;
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        parent.directory.set_times(times)?;
        parent.verify()?;
        Ok(true)
    }

    fn parent(&self, relative: &Path, create: bool) -> io::Result<CopyParent<'_>> {
        same_identity(&self.directory, &open_directory(&self.path)?.metadata()?)?;
        let mut directory = self.directory.try_clone()?;
        let mut path = self.path.clone();
        #[cfg(windows)]
        let mut ancestors = Vec::new();
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(io::Error::other("unsafe directory component"));
            };
            path.push(name);
            #[cfg(unix)]
            {
                use crate::io_utils::open_entry_nofollow;
                use rustix::fs::{Mode, mkdirat};
                directory = match open_entry_nofollow(&directory, name, true) {
                    Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                        match mkdirat(&directory, name, Mode::RWXU) {
                            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                            Err(e) => return Err(e.into()),
                        }
                        open_entry_nofollow(&directory, name, true)?
                    }
                    other => other?,
                };
            }
            #[cfg(windows)]
            {
                if create {
                    match fs::create_dir(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                }
                ancestors.push(directory);
                directory = open_directory(&path)?;
            }
        }
        let parent = CopyParent {
            root: self,
            directory,
            path,
            #[cfg(windows)]
            _ancestors: ancestors,
        };
        parent.verify()?;
        Ok(parent)
    }
}

struct CopyParent<'a> {
    root: &'a ScannedCopyRoot,
    path: PathBuf,
    directory: File,
    #[cfg(windows)]
    _ancestors: Vec<File>,
}

impl CopyParent<'_> {
    fn verify(&self) -> io::Result<()> {
        let root = open_directory(&self.root.path)?;
        same_identity(&self.root.directory, &root.metadata()?)?;
        #[cfg(unix)]
        let current = crate::io_utils::open_descendant_nofollow(
            &root,
            self.path
                .strip_prefix(&self.root.path)
                .map_err(io::Error::other)?,
            true,
        )?;
        #[cfg(not(unix))]
        let current = open_directory(&self.path)?;
        same_identity(&self.directory, &current.metadata()?)
    }

    fn stage(&self) -> io::Result<CopyStage<'_, '_>> {
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags, openat};
            // All writes and cleanup use the open parent, even if its name changes.
            tempfile::Builder::new()
                .prefix(".pemia-copy-")
                .disable_cleanup(true)
                .make_in(&self.path, |candidate| {
                    let name = candidate
                        .file_name()
                        .ok_or_else(|| io::Error::other("missing stage name"))?;
                    Ok(File::from(openat(
                        &self.directory,
                        name,
                        OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
                        Mode::RUSR | Mode::WUSR,
                    )?))
                })?
        };
        #[cfg(not(unix))]
        let file = NamedTempFile::new_in(&self.path)?;
        Ok(CopyStage { parent: self, file })
    }
}

struct CopyStage<'a, 'b> {
    parent: &'a CopyParent<'b>,
    file: NamedTempFile,
}

impl CopyStage<'_, '_> {
    #[cfg(unix)]
    fn observed_name(&self) -> io::Result<&OsStr> {
        let name = self
            .file
            .path()
            .file_name()
            .ok_or_else(|| io::Error::other("missing stage name"))?;
        let current = crate::io_utils::open_entry_nofollow(&self.parent.directory, name, false)?;
        same_identity(self.file.as_file(), &current.metadata()?)?;
        Ok(name)
    }

    fn publish(self, name: &OsStr) -> io::Result<()> {
        self.parent.verify()?;
        #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
        {
            use rustix::fs::{RenameFlags, renameat_with};
            let parent = &self.parent.directory;
            renameat_with(
                parent,
                self.observed_name()?,
                parent,
                name,
                RenameFlags::NOREPLACE,
            )?;
        }
        #[cfg(all(
            unix,
            not(any(target_vendor = "apple", target_os = "linux", target_os = "android"))
        ))]
        rustix::fs::linkat(
            &self.parent.directory,
            self.observed_name()?,
            &self.parent.directory,
            name,
            rustix::fs::AtFlags::empty(),
        )?;
        let path = self.parent.path.join(name);
        #[cfg(not(unix))]
        let published = &self.file.persist_noclobber(&path).map_err(|e| e.error)?;
        #[cfg(unix)]
        let published = self.file.as_file();
        self.parent.verify()?;
        same_identity(published, &fs::symlink_metadata(path)?)
    }
}

#[cfg(unix)]
impl Drop for CopyStage<'_, '_> {
    fn drop(&mut self) {
        if let Ok(name) = self.observed_name()
            && let Err(e) =
                rustix::fs::unlinkat(&self.parent.directory, name, rustix::fs::AtFlags::empty())
        {
            tracing::warn!(error = %e, "could not remove observed copy staging file");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn scan_copy_accepts_exact_replay_and_preserves_conflicting_metadata() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("output");
        fs::write(&input, b"same bytes")?;
        fs::create_dir(&output)?;
        let root = ScannedCopyRoot::open(&output)?;
        let source = FinalInputObservation::capture(&input)?;
        let relative = Path::new("nested/note.txt");
        assert!(root.publish(relative, &source)?);
        assert!(!root.publish(relative, &source)?);
        let existing = output.join(relative);
        let changed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_400_000_000);
        File::open(&existing)?.set_modified(changed)?;
        assert!(root.publish(relative, &source).is_err());
        assert_eq!(fs::metadata(&existing)?.modified()?, changed);
        assert_eq!(fs::read(existing)?, fs::read(input)?);
        Ok(())
    }

    #[test]
    fn renamed_copy_parent_does_not_publish_or_clean_in_replacement() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = ScannedCopyRoot::open(temp.path())?;
        let parent = root.parent(Path::new("nested"), true)?;
        let stage = parent.stage()?;
        let name = stage
            .file
            .path()
            .file_name()
            .ok_or_else(|| io::Error::other("missing test stage name"))?
            .to_owned();
        let old = temp.path().join("old");
        fs::rename(&parent.path, &old)?;
        fs::create_dir(&parent.path)?;
        fs::write(parent.path.join(&name), b"replacement")?;
        assert!(stage.publish(OsStr::new("result")).is_err());
        assert_eq!(fs::read(parent.path.join(&name))?, b"replacement");
        assert!(!old.join(name).exists());
        assert!(!parent.path.join("result").exists());
        Ok(())
    }
}
