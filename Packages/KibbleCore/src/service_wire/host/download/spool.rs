use super::super::ownership::Ownership;
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    string::ToString,
    sync::Arc,
};

const DOWNLOAD_PREFIX: &str = ".kibble-download-";
const UPLOAD_PREFIX: &str = ".kibble-upload-";

pub(in crate::service_wire::host) enum SpoolKind {
    Download,
    Upload,
}

pub(in crate::service_wire::host) struct Spool {
    pub file: PathBuf,
    // The directory stays leased even when an in-flight task outlives its host.
    _owner: Arc<Ownership>,
}

impl Spool {
    pub fn reserve(owner: Arc<Ownership>, id: &str, kind: SpoolKind) -> io::Result<Self> {
        let prefix = match kind {
            SpoolKind::Download => DOWNLOAD_PREFIX,
            SpoolKind::Upload => UPLOAD_PREFIX,
        };
        let directory = owner.directory.join(std::format!("{prefix}{id}"));
        let builder = DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&directory)?;
        Ok(Self {
            file: directory.join("body"),
            _owner: owner,
        })
    }

    pub fn reclaim(owner: &Ownership) -> io::Result<()> {
        for entry in fs::read_dir(&owner.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let managed = name
                .to_str()
                .and_then(|name| {
                    name.strip_prefix(DOWNLOAD_PREFIX)
                        .or_else(|| name.strip_prefix(UPLOAD_PREFIX))
                })
                .is_some_and(|id| {
                    uuid::Uuid::parse_str(id).is_ok_and(|parsed| {
                        parsed.get_version_num() == 4
                            && parsed.to_string().to_ascii_uppercase() == id
                    })
                });
            if managed && directory_entry(&entry)? {
                remove(&entry.path())?;
            }
        }
        Ok(())
    }

    pub fn open(&self, expected: u64) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(OPEN_REPARSE_POINT);
        }
        let file = options.open(&self.file)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const REPARSE_POINT: u32 = 0x0000_0400;
            if metadata.file_attributes() & REPARSE_POINT != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(file)
    }

    pub fn create_staging_file(&self) -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&self.file)
    }

    pub fn cleanup(&self) -> io::Result<()> {
        remove(self.file.parent().expect("spool has a private parent"))
    }
}

fn directory_entry(entry: &fs::DirEntry) -> io::Result<bool> {
    let metadata = entry.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x0000_0400;
        if metadata.file_attributes() & REPARSE_POINT != 0 {
            return Ok(false);
        }
    }
    Ok(metadata.is_dir() && !metadata.file_type().is_symlink())
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

fn remove(directory: &Path) -> io::Result<()> {
    match fs::remove_file(directory.join("body")) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match fs::remove_dir(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
