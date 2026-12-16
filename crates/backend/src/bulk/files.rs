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
        let stem = name.split('.').next()?.to_ascii_uppercase();
        if stem.is_empty()
            || name.len() > 200
            || name.ends_with('.')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || matches!(
                stem.as_bytes(),
                [b'C', b'O', b'M', b'0'..=b'9'] | [b'L', b'P', b'T', b'0'..=b'9']
            )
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
            use std::os::windows::fs::OpenOptionsExt as _;
            self.directory.metadata().ok()?;
            File::options()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ: exclude writers and renames during capture.
                .custom_flags(0x0020_0000) // FILE_FLAG_OPEN_REPARSE_POINT
                .open(self.path.join(name))
                .ok()?
        };
        let before = inspect(&file, limit)?;
        read_checked(&file, before)
    }
}

type Stamp = (u64, std::time::SystemTime);

fn inspect(file: &File, limit: usize) -> Option<Stamp> {
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return None;
    }
    #[cfg(windows)]
    {
        let info = winapi_util::file::information(file).ok()?;
        if info.is_hidden() || info.file_attributes() & 0x400 != 0 || info.number_of_links() != 1 {
            return None;
        }
    }
    Some((meta.len(), meta.modified().ok()?))
}

fn read_checked(file: &File, before: Stamp) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    file.take(before.0 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == before.0 && inspect(file, bytes.len())? == before).then_some(bytes)
}

#[test]
fn truncation_between_inspection_and_capture_is_rejected() {
    let file = tempfile::tempfile().expect("file");
    file.set_len(8).expect("initial length");
    let before = (
        8,
        file.metadata().expect("metadata").modified().expect("time"),
    );
    file.set_len(3).expect("truncate");
    assert_eq!(read_checked(&file, before), None);
}
