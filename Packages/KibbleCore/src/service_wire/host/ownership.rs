use super::HostOpenError;
use fs2::FileExt;
use std::{
    format,
    fs::{File, OpenOptions},
    io,
    io::{Read, Write},
    path::{Path, PathBuf},
    string::{String, ToString},
    vec::Vec,
};

pub(super) struct Ownership {
    pub directory: PathBuf,
    _lease: File,
}

pub(super) fn acquire(directory: PathBuf) -> Result<Ownership, HostOpenError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    configure(&mut options);
    let file = options
        .open(directory.join("service.lock"))
        .map_err(HostOpenError::Io)?;
    if !regular_file(&file).map_err(HostOpenError::Io)? {
        return Err(HostOpenError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service.lock must be a regular file",
        )));
    }
    FileExt::try_lock_exclusive(&file).map_err(|error| {
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            HostOpenError::OwnerBusy
        } else {
            HostOpenError::Io(error)
        }
    })?;
    Ok(Ownership {
        directory,
        _lease: file,
    })
}

/// Reuse the installed Swift identity while holding the same service lock.
pub(super) fn installation_identity(directory: &Path) -> Result<String, HostOpenError> {
    const MAXIMUM_BYTES: usize = 4096;
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Identity {
        #[serde(rename = "instanceID")]
        id: String,
    }
    let path = directory.join("instance.json");
    match File::open(&path) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(MAXIMUM_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(HostOpenError::Io)?;
            let info = serde_json::from_slice::<Identity>(&bytes)
                .ok()
                .filter(|info| !info.id.is_empty() && bytes.len() <= MAXIMUM_BYTES)
                .ok_or_else(|| {
                    HostOpenError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid service installation identity",
                    ))
                })?;
            Ok(info.id)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let id = uuid::Uuid::new_v4().to_string();
            let bytes = serde_json::to_vec(&Identity { id: id.clone() })
                .map_err(|error| HostOpenError::Io(io::Error::other(error)))?;
            let staging = directory.join(format!(".instance-{}", uuid::Uuid::new_v4()));
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staging)
                .map_err(HostOpenError::Io)?;
            let result = file.write_all(&bytes).and_then(|()| file.sync_all());
            drop(file);
            if let Err(error) = result.and_then(|()| std::fs::rename(&staging, &path)) {
                let _ = std::fs::remove_file(staging);
                return Err(HostOpenError::Io(error));
            }
            Ok(id)
        }
        Err(error) => Err(HostOpenError::Io(error)),
    }
}

#[cfg(unix)]
fn configure(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
}

#[cfg(unix)]
fn regular_file(file: &File) -> io::Result<bool> {
    Ok(file.metadata()?.is_file())
}

#[cfg(windows)]
fn configure(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x0000_0003;
    options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ_WRITE);
}

#[cfg(windows)]
fn regular_file(file: &File) -> io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let metadata = file.metadata()?;
    Ok(metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}
