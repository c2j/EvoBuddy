//! Descriptor-anchored, symlink-refusing reads for persistent transfer files.
//!
//! The parent directory and final component are opened with `O_NOFOLLOW`
//! relative handles (`openat`), then identity, size and content are checked on
//! the same descriptor. This closes check-then-read windows where a symlink or
//! replacement file could be swapped in between `symlink_metadata` and `read`.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecureReadError {
    NotFound(String),
    Symlink(String),
    NotRegular(String),
    TooLarge(String),
    Changed(String),
    Other(String),
}

impl fmt::Display for SecureReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(message)
            | Self::Symlink(message)
            | Self::NotRegular(message)
            | Self::TooLarge(message)
            | Self::Changed(message)
            | Self::Other(message) => write!(f, "{message}"),
        }
    }
}

impl SecureReadError {
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }
}

#[cfg(unix)]
mod imp {
    use super::SecureReadError;
    use sha2::{Digest, Sha256};
    use std::ffi::{CString, OsStr};
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::path::{Path, PathBuf};

    pub struct PinnedRegular {
        file: File,
        dir: File,
        name: CString,
        path: PathBuf,
        subject: String,
        dev: u64,
        ino: u64,
        size: u64,
    }

    impl fmt::Debug for PinnedRegular {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("PinnedRegular")
                .field("path", &self.path)
                .field("dev", &self.dev)
                .field("ino", &self.ino)
                .field("size", &self.size)
                .finish()
        }
    }

    use std::fmt;

    fn cstring(value: &OsStr, label: &str, path: &Path, subject: &str) -> Result<CString, SecureReadError> {
        CString::new(value.as_bytes()).map_err(|_| {
            SecureReadError::Other(format!(
                "{subject} {} {label} contains a NUL byte",
                path.display()
            ))
        })
    }

    fn classify_open_error(
        error: std::io::Error,
        path: &Path,
        subject: &str,
        label: &str,
    ) -> SecureReadError {
        match error.raw_os_error() {
            Some(libc::ENOENT) => SecureReadError::NotFound(format!(
                "{subject} {} unavailable: {error}",
                path.display()
            )),
            Some(libc::ELOOP) => SecureReadError::Symlink(format!(
                "{subject} {} must not traverse a symlink ({label}): {error}",
                path.display()
            )),
            Some(libc::ENOTDIR) => SecureReadError::NotRegular(format!(
                "{subject} {} is not reachable through real directories ({label}): {error}",
                path.display()
            )),
            _ => SecureReadError::Other(format!(
                "cannot open {subject} {} ({label}): {error}",
                path.display()
            )),
        }
    }

    fn open_dir_parent(path: &Path, subject: &str) -> Result<(File, CString), SecureReadError> {
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty());
        let parent = parent.unwrap_or_else(|| Path::new("."));
        let name = path.file_name().ok_or_else(|| {
            SecureReadError::Other(format!("{subject} {} has no file name", path.display()))
        })?;
        let parent_c = cstring(parent.as_os_str(), "parent path", path, subject)?;
        let name_c = cstring(name, "file name", path, subject)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        let fd = unsafe { libc::open(parent_c.as_ptr(), flags) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            // macOS reports ENOTDIR (not ELOOP) when O_DIRECTORY|O_NOFOLLOW
            // meets a symlinked final parent component. Never classify that
            // as NotFound: callers treat NotFound as "journal absent".
            if error.raw_os_error() == Some(libc::ENOTDIR)
                && std::fs::symlink_metadata(parent)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(false)
            {
                return Err(SecureReadError::Symlink(format!(
                    "{subject} {} must not traverse a symlink (parent directory): {error}",
                    path.display()
                )));
            }
            return Err(classify_open_error(error, path, subject, "parent directory"));
        }
        let dir = unsafe { File::from_raw_fd(fd) };
        let metadata = dir.metadata().map_err(|error| {
            SecureReadError::Other(format!(
                "cannot stat parent directory of {subject} {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_dir() {
            return Err(SecureReadError::NotRegular(format!(
                "parent of {subject} {} is not a directory",
                path.display()
            )));
        }
        Ok((dir, name_c))
    }

    fn fstat(fd: i32, path: &Path, subject: &str) -> Result<libc::stat, SecureReadError> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let rc = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
        if rc != 0 {
            return Err(SecureReadError::Other(format!(
                "cannot stat {subject} {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            )));
        }
        Ok(unsafe { stat.assume_init() })
    }

    fn fstatat(
        dir: &File,
        name: &CString,
        path: &Path,
        subject: &str,
    ) -> Result<libc::stat, SecureReadError> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
        let rc = unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(SecureReadError::Other(format!(
                "cannot stat {subject} {} via parent: {}",
                path.display(),
                std::io::Error::last_os_error()
            )));
        }
        Ok(unsafe { stat.assume_init() })
    }

    fn stat_is_regular(stat: &libc::stat) -> bool {
        (stat.st_mode & libc::S_IFMT) == libc::S_IFREG
    }

    fn stat_is_symlink(stat: &libc::stat) -> bool {
        (stat.st_mode & libc::S_IFMT) == libc::S_IFLNK
    }

    impl PinnedRegular {
        pub fn open(path: &Path, subject: &str) -> Result<Self, SecureReadError> {
            let (dir, name) = open_dir_parent(path, subject)?;
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                return Err(classify_open_error(error, path, subject, "file"));
            }
            let file = unsafe { File::from_raw_fd(fd) };
            let stat = fstat(file.as_raw_fd(), path, subject)?;
            if it_is_symlink(&stat) {
                return Err(SecureReadError::Symlink(format!(
                    "{subject} {} must be a regular file (symlink refused)",
                    path.display()
                )));
            }
            if !stat_is_regular(&stat) {
                return Err(SecureReadError::NotRegular(format!(
                    "{subject} {} must be a regular file",
                    path.display()
                )));
            }
            let path_entry = fstatat(&dir, &name, path, subject)?;
            if stat_is_symlink(&path_entry) {
                return Err(SecureReadError::Symlink(format!(
                    "{subject} {} was replaced by a symlink during open",
                    path.display()
                )));
            }
            if path_entry.st_dev as u64 != stat.st_dev as u64
                || path_entry.st_ino as u64 != stat.st_ino as u64
            {
                return Err(SecureReadError::Changed(format!(
                    "{subject} {} changed identity during open",
                    path.display()
                )));
            }
            Ok(Self {
                file,
                dir,
                name,
                path: path.to_path_buf(),
                subject: subject.to_string(),
                dev: stat.st_dev as u64,
                ino: stat.st_ino as u64,
                size: stat.st_size.max(0) as u64,
            })
        }

        pub fn len(&self) -> u64 {
            self.size
        }

        pub fn file_mut(&mut self) -> &mut File {
            &mut self.file
        }

        pub fn rewind(&mut self) -> Result<(), SecureReadError> {
            self.file.seek(SeekFrom::Start(0)).map_err(|error| {
                SecureReadError::Other(format!(
                    "cannot rewind {} {}: {error}",
                    self.subject,
                    self.path.display()
                ))
            })?;
            Ok(())
        }

        pub fn verify_unchanged(&self) -> Result<(), SecureReadError> {
            let stat = fstat(self.file.as_raw_fd(), &self.path, &self.subject)?;
            if !stat_is_regular(&stat)
                || stat.st_dev as u64 != self.dev
                || stat.st_ino as u64 != self.ino
                || stat.st_size.max(0) as u64 != self.size
            {
                return Err(SecureReadError::Changed(format!(
                    "{} {} changed while being read",
                    self.subject,
                    self.path.display()
                )));
            }
            let entry = fstatat(&self.dir, &self.name, &self.path, &self.subject)?;
            if stat_is_symlink(&entry) {
                return Err(SecureReadError::Symlink(format!(
                    "{} {} was replaced by a symlink while being read",
                    self.subject,
                    self.path.display()
                )));
            }
            if !stat_is_regular(&entry)
                || entry.st_dev as u64 != self.dev
                || entry.st_ino as u64 != self.ino
            {
                return Err(SecureReadError::Changed(format!(
                    "{} {} changed identity while being read",
                    self.subject,
                    self.path.display()
                )));
            }
            Ok(())
        }

        pub fn read_all(&mut self, max_bytes: u64) -> Result<Vec<u8>, SecureReadError> {
            if self.size > max_bytes {
                return Err(SecureReadError::TooLarge(format!(
                    "{} {} is {} bytes (limit {max_bytes})",
                    self.subject,
                    self.path.display(),
                    self.size
                )));
            }
            self.rewind()?;
            let mut bytes = Vec::with_capacity(self.size.min(max_bytes) as usize);
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = self.file.read(&mut buffer).map_err(|error| {
                    SecureReadError::Other(format!(
                        "cannot read {} {}: {error}",
                        self.subject,
                        self.path.display()
                    ))
                })?;
                if read == 0 {
                    break;
                }
                if bytes.len() as u64 + read as u64 > max_bytes {
                    return Err(SecureReadError::TooLarge(format!(
                        "{} {} exceeded the {max_bytes} byte limit while reading",
                        self.subject,
                        self.path.display()
                    )));
                }
                bytes.extend_from_slice(&buffer[..read]);
            }
            if bytes.len() as u64 != self.size {
                return Err(SecureReadError::Changed(format!(
                    "{} {} changed size while being read ({} vs {})",
                    self.subject,
                    self.path.display(),
                    bytes.len(),
                    self.size
                )));
            }
            self.verify_unchanged()?;
            Ok(bytes)
        }

        pub fn sha256_stream(&mut self) -> Result<(u64, String), SecureReadError> {
            self.rewind()?;
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = self.file.read(&mut buffer).map_err(|error| {
                    SecureReadError::Other(format!(
                        "cannot read {} {}: {error}",
                        self.subject,
                        self.path.display()
                    ))
                })?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                size += read as u64;
            }
            if size != self.size {
                return Err(SecureReadError::Changed(format!(
                    "{} {} changed size while hashing ({} vs {})",
                    self.subject,
                    self.path.display(),
                    size,
                    self.size
                )));
            }
            self.verify_unchanged()?;
            Ok((size, format!("sha256:{:x}", hasher.finalize())))
        }
    }

    fn it_is_symlink(stat: &libc::stat) -> bool {
        stat_is_symlink(stat)
    }

    pub fn read_regular_nofollow(
        path: &Path,
        max_bytes: u64,
        subject: &str,
    ) -> Result<Vec<u8>, SecureReadError> {
        let mut pinned = PinnedRegular::open(path, subject)?;
        pinned.read_all(max_bytes)
    }

    pub fn sha256_regular_nofollow(
        path: &Path,
        subject: &str,
    ) -> Result<(u64, String), SecureReadError> {
        let mut pinned = PinnedRegular::open(path, subject)?;
        pinned.sha256_stream()
    }

    pub fn verify_directory_nofollow(path: &Path, subject: &str) -> Result<(), SecureReadError> {
        // Re-open the directory itself through its parent with O_NOFOLLOW so
        // ancestors may be symlinks (e.g. /var on macOS) but the final object
        // must be a real directory.
        let (dir, name) = open_dir_parent(path, subject)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            let is_link = error.raw_os_error() == Some(libc::ENOTDIR)
                && std::fs::symlink_metadata(path)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(false);
            if error.raw_os_error() == Some(libc::ELOOP) || is_link {
                return Err(SecureReadError::Symlink(format!(
                    "{subject} {} must be a real directory, not a symlink",
                    path.display()
                )));
            }
            if error.raw_os_error() == Some(libc::ENOTDIR) {
                return Err(SecureReadError::NotRegular(format!(
                    "{subject} {} is not a directory",
                    path.display()
                )));
            }
            return Err(classify_open_error(error, path, subject, "directory"));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let metadata = file.metadata().map_err(|error| {
            SecureReadError::Other(format!(
                "cannot stat {subject} {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_dir() {
            return Err(SecureReadError::NotRegular(format!(
                "{subject} {} is not a directory",
                path.display()
            )));
        }
        Ok(())
    }
}

#[cfg(unix)]
pub(crate) use imp::{
    read_regular_nofollow, sha256_regular_nofollow, verify_directory_nofollow, PinnedRegular,
};

#[cfg(not(unix))]
mod imp {
    use super::SecureReadError;
    use sha2::{Digest, Sha256};
    use std::fs::File;
    use std::io::Read;
    use std::path::{Path, PathBuf};

    pub struct PinnedRegular {
        file: File,
        path: PathBuf,
        subject: String,
        size: u64,
    }

    impl PinnedRegular {
        pub fn open(path: &Path, subject: &str) -> Result<Self, SecureReadError> {
            let metadata = std::fs::symlink_metadata(path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    SecureReadError::NotFound(format!("{subject} {} unavailable: {error}", path.display()))
                } else {
                    SecureReadError::Other(format!("cannot inspect {subject} {}: {error}", path.display()))
                }
            })?;
            if metadata.file_type().is_symlink() {
                return Err(SecureReadError::Symlink(format!(
                    "{subject} {} must be a regular file (symlink refused)",
                    path.display()
                )));
            }
            if !metadata.is_file() {
                return Err(SecureReadError::NotRegular(format!(
                    "{subject} {} must be a regular file",
                    path.display()
                )));
            }
            let file = File::open(path).map_err(|error| {
                SecureReadError::Other(format!("cannot open {subject} {}: {error}", path.display()))
            })?;
            Ok(Self {
                file,
                path: path.to_path_buf(),
                subject: subject.to_string(),
                size: metadata.len(),
            })
        }

        pub fn len(&self) -> u64 {
            self.size
        }

        pub fn file_mut(&mut self) -> &mut File {
            &mut self.file
        }

        pub fn rewind(&mut self) -> Result<(), SecureReadError> {
            use std::io::{Seek, SeekFrom};
            self.file.seek(SeekFrom::Start(0)).map_err(|error| {
                SecureReadError::Other(format!("cannot rewind {}: {error}", self.subject))
            })?;
            Ok(())
        }

        pub fn verify_unchanged(&self) -> Result<(), SecureReadError> {
            Ok(())
        }

        pub fn read_all(&mut self, max_bytes: u64) -> Result<Vec<u8>, SecureReadError> {
            if self.size > max_bytes {
                return Err(SecureReadError::TooLarge(format!(
                    "{} {} is {} bytes (limit {max_bytes})",
                    self.subject, self.path.display(), self.size
                )));
            }
            self.rewind()?;
            let mut bytes = Vec::new();
            self.file.read_to_end(&mut bytes).map_err(|error| {
                SecureReadError::Other(format!("cannot read {}: {error}", self.subject))
            })?;
            Ok(bytes)
        }

        pub fn sha256_stream(&mut self) -> Result<(u64, String), SecureReadError> {
            self.rewind()?;
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                let read = self.file.read(&mut buffer).map_err(|error| {
                    SecureReadError::Other(format!("cannot read {}: {error}", self.subject))
                })?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                size += read as u64;
            }
            Ok((size, format!("sha256:{:x}", hasher.finalize())))
        }
    }

    pub fn read_regular_nofollow(
        path: &Path,
        max_bytes: u64,
        subject: &str,
    ) -> Result<Vec<u8>, SecureReadError> {
        let mut pinned = PinnedRegular::open(path, subject)?;
        pinned.read_all(max_bytes)
    }

    pub fn sha256_regular_nofollow(
        path: &Path,
        subject: &str,
    ) -> Result<(u64, String), SecureReadError> {
        let mut pinned = PinnedRegular::open(path, subject)?;
        pinned.sha256_stream()
    }

    pub fn verify_directory_nofollow(path: &Path, subject: &str) -> Result<(), SecureReadError> {
        let metadata = std::fs::symlink_metadata(path).map_err(|error| {
            SecureReadError::Other(format!("cannot inspect {subject} {}: {error}", path.display()))
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(SecureReadError::Symlink(format!(
                "{subject} {} must be a real directory",
                path.display()
            )));
        }
        Ok(())
    }
}

#[cfg(not(unix))]
pub(crate) use imp::{
    read_regular_nofollow, sha256_regular_nofollow, verify_directory_nofollow, PinnedRegular,
};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn private_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "eb-secure-fs-{label}-{}-{}",
            std::process::id(),
            crate::random_hex(8).unwrap()
        ));
        std::fs::DirBuilder::new().create(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn nofollow_reads_refuse_final_and_parent_symlinks() {
        let dir = private_dir("symlink");
        let real_dir = dir.join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let real_file = real_dir.join("data.json");
        std::fs::write(&real_file, b"{\"ok\":true}").unwrap();

        let bytes = read_regular_nofollow(&real_file, 1024, "data").unwrap();
        assert_eq!(bytes, b"{\"ok\":true}");
        let (size, digest) = sha256_regular_nofollow(&real_file, "data").unwrap();
        assert_eq!(size, bytes.len() as u64);
        assert_eq!(digest, crate::sha256_bytes(&bytes));

        let final_link = dir.join("final-link.json");
        symlink(&real_file, &final_link).unwrap();
        let error = read_regular_nofollow(&final_link, 1024, "data").unwrap_err();
        assert!(matches!(error, SecureReadError::Symlink(_)), "{error:?}");
        assert!(matches!(
            sha256_regular_nofollow(&final_link, "data").unwrap_err(),
            SecureReadError::Symlink(_)
        ));
        assert!(matches!(
            PinnedRegular::open(&final_link, "data").unwrap_err(),
            SecureReadError::Symlink(_)
        ));

        let parent_link = dir.join("parent-link");
        symlink(&real_dir, &parent_link).unwrap();
        let through_parent = parent_link.join("data.json");
        let error = read_regular_nofollow(&through_parent, 1024, "data").unwrap_err();
        assert!(matches!(error, SecureReadError::Symlink(_)), "{error:?}");
        assert!(matches!(
            PinnedRegular::open(&through_parent, "data").unwrap_err(),
            SecureReadError::Symlink(_)
        ));

        let error = read_regular_nofollow(&real_dir, 1024, "data").unwrap_err();
        assert!(matches!(error, SecureReadError::NotRegular(_)), "{error:?}");

        verify_directory_nofollow(&real_dir, "dir").unwrap();
        let dir_link = dir.join("dir-link");
        symlink(&real_dir, &dir_link).unwrap();
        let error = verify_directory_nofollow(&dir_link, "dir").unwrap_err();
        assert!(matches!(error, SecureReadError::Symlink(_)), "{error:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pinned_descriptor_detects_in_place_modification_and_path_swap() {
        let dir = private_dir("pinned");
        let path = dir.join("pinned.json");
        std::fs::write(&path, b"original").unwrap();

        let mut pinned = PinnedRegular::open(&path, "journal").unwrap();
        assert_eq!(pinned.len(), 8);
        pinned.verify_unchanged().unwrap();
        {
            let mut writer = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writer.write_all(b"!").unwrap();
            writer.flush().unwrap();
        }
        let error = pinned.verify_unchanged().unwrap_err();
        assert!(matches!(error, SecureReadError::Changed(_)), "{error:?}");
        let mut bytes = Vec::new();
        pinned.read_all(1024).unwrap_err();
        let _ = pinned.rewind().unwrap();
        let _ = pinned.file_mut().read(&mut bytes);

        // A replacement at the same path must not be read through the pinned
        // descriptor identity check: both the path entry and the content are
        // re-verified against the opened descriptor.
        let path2 = dir.join("swapped.json");
        std::fs::write(&path2, b"before!!").unwrap();
        let mut pinned = PinnedRegular::open(&path2, "journal").unwrap();
        let moved = dir.join("swapped-moved.json");
        let other = dir.join("other.json");
        std::fs::write(&other, b"other!!!").unwrap();
        std::fs::rename(&path2, &moved).unwrap();
        symlink(&other, &path2).unwrap();
        let error = pinned.verify_unchanged().unwrap_err();
        assert!(matches!(error, SecureReadError::Symlink(_)), "{error:?}");
        assert!(matches!(
            pinned.read_all(1024).unwrap_err(),
            SecureReadError::Symlink(_) | SecureReadError::Changed(_)
        ));

        // Replacing with a regular file (new inode) is also caught.
        std::fs::remove_file(&path2).unwrap();
        std::fs::write(&path2, b"replaced").unwrap();
        let error = pinned.verify_unchanged().unwrap_err();
        assert!(matches!(error, SecureReadError::Changed(_)), "{error:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
