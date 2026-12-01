use anyhow::{Result, ensure};
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

#[cfg(windows)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    volume: u64,
    file: u64,
}

pub fn open_read_nofollow(path: &Path) -> Result<File> {
    open_nofollow(path, false)
}

fn open_nofollow(path: &Path, writable: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "Input is not a regular file");
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                == 0,
            "Input is a reparse point"
        );
    }
    Ok(file)
}

pub(crate) fn sync_before_publish(path: &Path) -> Result<()> {
    open_nofollow(path, cfg!(windows))?.sync_all()?;
    Ok(())
}

#[cfg(windows)]
pub fn file_identity(file: &File) -> Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The borrowed File holds its handle for the call and info points
    // to a live, writable BY_HANDLE_FILE_INFORMATION.
    let result = unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &mut info) };
    ensure!(
        result != 0,
        "Cannot inspect file identity: {}",
        std::io::Error::last_os_error()
    );
    Ok(FileIdentity {
        volume: u64::from(info.dwVolumeSerialNumber),
        file: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}
