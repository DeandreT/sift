//! Only a single portable leaf in a directory explicitly selected by the user.
use std::fs::File;
use std::path::Path;

pub(super) struct Root {
    directory: File,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

impl Root {
    pub(super) fn open(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        let directory = File::open(path)?;
        #[cfg(windows)]
        let directory = {
            use std::os::windows::fs::OpenOptionsExt as _;
            // Pin the selected directory without sharing delete access.
            File::options()
                .read(true)
                .share_mode(3)
                .custom_flags(0x0200_0000)
                .open(path)?
        };
        if !directory.metadata()?.is_dir() {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        Ok(Self {
            directory,
            #[cfg(not(unix))]
            path: path.canonicalize()?,
        })
    }

    pub(super) fn read(&self, name: &str, limit: usize) -> Option<Vec<u8>> {
        use std::io::Read as _;
        let stem = name.split('.').next()?.to_ascii_uppercase();
        if stem.is_empty()
            || name.len() > 200
            || name.ends_with('.')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || stem.starts_with("COM") && stem.len() == 4
            || stem.starts_with("LPT") && stem.len() == 4
        {
            return None;
        }
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags, openat};
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            File::from(openat(&self.directory, name, flags, Mode::empty()).ok()?)
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
            self.directory.metadata().ok()?;
            let file = File::options()
                .read(true)
                .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
                .open(self.path.join(name))
                .ok()?;
            if file.metadata().ok()?.file_attributes() & 0x400 != 0 {
                return None;
            }
            file
        };
        let meta = file.metadata().ok()?;
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
            return None;
        }
        if !meta.is_file() || meta.len() > limit as u64 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() <= limit).then_some(bytes)
    }
}
