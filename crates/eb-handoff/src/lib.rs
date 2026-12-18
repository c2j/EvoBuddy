use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffManifest {
    pub schema_version: u32,
    pub task_id: String,
    pub execution_id: String,
    pub migration_id: String,
    pub source_platform: String,
    pub image_digest: String,
    pub agent_id: String,
    pub agent_version: String,
    pub files: Vec<FileEntry>,
    pub deleted_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub executable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValidationLimits {
    pub max_files: usize,
    pub max_file_size: u64,
    pub max_total_size: u64,
}

impl Default for ValidationLimits {
    fn default() -> Self {
        Self {
            max_files: 100_000,
            max_file_size: 4 * 1024 * 1024 * 1024,
            max_total_size: 64 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValidationError {
    UnsupportedSchema(u32),
    MissingField(&'static str),
    InvalidDigest(String),
    InvalidPath(String),
    DuplicatePath(String),
    TooManyFiles {
        actual: usize,
        limit: usize,
    },
    FileTooLarge {
        path: String,
        actual: u64,
        limit: u64,
    },
    PackageTooLarge {
        actual: u64,
        limit: u64,
    },
    SizeOverflow,
    ContentSizeMismatch {
        path: String,
        expected: u64,
        actual: u64,
    },
    ContentHashMismatch {
        path: String,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(version) => write!(f, "unsupported schema version {version}"),
            Self::MissingField(field) => write!(f, "missing required field {field}"),
            Self::InvalidDigest(value) => write!(f, "invalid sha256 digest {value:?}"),
            Self::InvalidPath(path) => write!(f, "invalid logical path {path:?}"),
            Self::DuplicatePath(path) => {
                write!(f, "duplicate or portable-case-colliding path {path:?}")
            }
            Self::TooManyFiles { actual, limit } => {
                write!(f, "file count {actual} exceeds limit {limit}")
            }
            Self::FileTooLarge {
                path,
                actual,
                limit,
            } => write!(f, "file {path:?} size {actual} exceeds limit {limit}"),
            Self::PackageTooLarge { actual, limit } => {
                write!(f, "package size {actual} exceeds limit {limit}")
            }
            Self::SizeOverflow => f.write_str("package size overflow"),
            Self::ContentSizeMismatch {
                path,
                expected,
                actual,
            } => write!(
                f,
                "file {path:?} size mismatch: expected {expected}, got {actual}"
            ),
            Self::ContentHashMismatch { path } => write!(f, "file {path:?} sha256 mismatch"),
        }
    }
}

impl std::error::Error for ValidationError {}

impl HandoffManifest {
    pub fn validate(&self, limits: ValidationLimits) -> Result<(), ValidationError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ValidationError::UnsupportedSchema(self.schema_version));
        }
        for (name, value) in [
            ("task_id", self.task_id.as_str()),
            ("execution_id", self.execution_id.as_str()),
            ("migration_id", self.migration_id.as_str()),
            ("source_platform", self.source_platform.as_str()),
            ("image_digest", self.image_digest.as_str()),
            ("agent_id", self.agent_id.as_str()),
            ("agent_version", self.agent_version.as_str()),
        ] {
            if value.trim().is_empty() {
                return Err(ValidationError::MissingField(name));
            }
        }
        validate_sha256(&self.image_digest)?;
        if self.files.len() > limits.max_files {
            return Err(ValidationError::TooManyFiles {
                actual: self.files.len(),
                limit: limits.max_files,
            });
        }

        let mut paths = HashSet::with_capacity(self.files.len() + self.deleted_paths.len());
        let file_paths: HashSet<String> = self
            .files
            .iter()
            .map(|file| portable_path_key(&file.path))
            .collect();
        let mut total = 0u64;
        for file in &self.files {
            validate_logical_path(&file.path)?;
            let key = portable_path_key(&file.path);
            if !paths.insert(key.clone()) {
                return Err(ValidationError::DuplicatePath(file.path.clone()));
            }
            let mut parent = String::new();
            let mut components = key.split('/').peekable();
            while let Some(component) = components.next() {
                if components.peek().is_some() {
                    if !parent.is_empty() {
                        parent.push('/');
                    }
                    parent.push_str(component);
                    if file_paths.contains(&parent) {
                        return Err(ValidationError::DuplicatePath(file.path.clone()));
                    }
                }
            }
            validate_sha256(&file.sha256)?;
            if file.size > limits.max_file_size {
                return Err(ValidationError::FileTooLarge {
                    path: file.path.clone(),
                    actual: file.size,
                    limit: limits.max_file_size,
                });
            }
            total = total
                .checked_add(file.size)
                .ok_or(ValidationError::SizeOverflow)?;
            if total > limits.max_total_size {
                return Err(ValidationError::PackageTooLarge {
                    actual: total,
                    limit: limits.max_total_size,
                });
            }
        }
        for path in &self.deleted_paths {
            validate_logical_path(path)?;
            if !paths.insert(portable_path_key(path)) {
                return Err(ValidationError::DuplicatePath(path.clone()));
            }
        }
        Ok(())
    }

    pub fn canonicalize(&mut self) {
        self.files.sort_by(|a, b| a.path.cmp(&b.path));
        self.deleted_paths.sort();
    }

    pub fn digest(&self) -> Result<String, serde_json::Error> {
        let mut canonical = self.clone();
        canonical.canonicalize();
        let bytes = serde_json::to_vec(&canonical)?;
        Ok(format!("sha256:{}", sha256_hex(&bytes)))
    }
}

pub fn file_entry(path: impl Into<String>, bytes: &[u8], executable: bool) -> FileEntry {
    FileEntry {
        path: path.into(),
        size: bytes.len() as u64,
        sha256: format!("sha256:{}", sha256_hex(bytes)),
        executable,
    }
}

#[derive(Debug)]
pub enum CollectionError {
    Io { path: PathBuf, source: std::io::Error },
    InvalidRoot(PathBuf),
    UnsupportedEntry(PathBuf),
    SourceChanged(PathBuf),
    Validation(ValidationError),
}

impl fmt::Display for CollectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "reading {}: {source}", path.display()),
            Self::InvalidRoot(path) => write!(f, "invalid handoff root {}", path.display()),
            Self::UnsupportedEntry(path) => write!(f, "unsupported filesystem entry {}", path.display()),
            Self::SourceChanged(path) => write!(f, "source changed while reading {}", path.display()),
            Self::Validation(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for CollectionError {}

pub fn collect_file_entries(root: &Path, limits: ValidationLimits) -> Result<Vec<FileEntry>, CollectionError> {
    let root_meta = std::fs::symlink_metadata(root).map_err(|source| CollectionError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    if !root_meta.is_dir() {
        return Err(CollectionError::InvalidRoot(root.to_path_buf()));
    }
    let mut entries = Vec::new();
    collect_dir(root, root, limits, &mut entries)?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let manifest = HandoffManifest {
        schema_version: SCHEMA_VERSION,
        task_id: "collection".into(),
        execution_id: "collection".into(),
        migration_id: "collection".into(),
        source_platform: "unknown".into(),
        image_digest: format!("sha256:{}", "0".repeat(64)),
        agent_id: "collection".into(),
        agent_version: "collection".into(),
        files: entries.clone(),
        deleted_paths: Vec::new(),
    };
    manifest.validate(limits).map_err(CollectionError::Validation)?;
    Ok(entries)
}

fn collect_dir(
    root: &Path,
    dir: &Path,
    limits: ValidationLimits,
    entries: &mut Vec<FileEntry>,
) -> Result<(), CollectionError> {
    let read_dir = std::fs::read_dir(dir).map_err(|source| CollectionError::Io {
        path: dir.to_path_buf(),
        source,
    })?;
    for item in read_dir {
        let item = item.map_err(|source| CollectionError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = item.path();
        let metadata = std::fs::symlink_metadata(&path).map_err(|source| CollectionError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(CollectionError::UnsupportedEntry(path));
        }
        if metadata.is_dir() {
            collect_dir(root, &path, limits, entries)?;
            continue;
        }
        if !metadata.is_file() {
            return Err(CollectionError::UnsupportedEntry(path));
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| CollectionError::InvalidRoot(root.to_path_buf()))?
            .to_string_lossy()
            .replace('\\', "/");
        validate_logical_path(&relative).map_err(CollectionError::Validation)?;
        if metadata.len() > limits.max_file_size {
            return Err(CollectionError::Validation(ValidationError::FileTooLarge {
                path: relative,
                actual: metadata.len(),
                limit: limits.max_file_size,
            }));
        }
        let mut file = std::fs::File::open(&path).map_err(|source| CollectionError::Io {
            path: path.clone(),
            source,
        })?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.read_to_end(&mut bytes).map_err(|source| CollectionError::Io {
            path: path.clone(),
            source,
        })?;
        let after = std::fs::symlink_metadata(&path).map_err(|source| CollectionError::Io {
            path: path.clone(),
            source,
        })?;
        if !after.is_file() || after.len() != metadata.len() {
            return Err(CollectionError::SourceChanged(path));
        }
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            after.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        entries.push(file_entry(relative, &bytes, executable));
        if entries.len() > limits.max_files {
            return Err(CollectionError::Validation(ValidationError::TooManyFiles {
                actual: entries.len(),
                limit: limits.max_files,
            }));
        }
    }
    Ok(())
}

pub fn verify_content(entry: &FileEntry, bytes: &[u8]) -> Result<(), ValidationError> {
    if entry.size != bytes.len() as u64 {
        return Err(ValidationError::ContentSizeMismatch {
            path: entry.path.clone(),
            expected: entry.size,
            actual: bytes.len() as u64,
        });
    }
    let actual = format!("sha256:{}", sha256_hex(bytes));
    if entry.sha256 != actual {
        return Err(ValidationError::ContentHashMismatch {
            path: entry.path.clone(),
        });
    }
    Ok(())
}

fn validate_logical_path(path: &str) -> Result<(), ValidationError> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
        || path.contains(':')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ValidationError::InvalidPath(path.to_string()));
    }
    Ok(())
}

fn portable_path_key(path: &str) -> String {
    path.nfc().flat_map(char::to_lowercase).collect()
}

fn validate_sha256(value: &str) -> Result<(), ValidationError> {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return Err(ValidationError::InvalidDigest(value.to_string()));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ValidationError::InvalidDigest(value.to_string()));
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(files: Vec<FileEntry>, deleted_paths: Vec<String>) -> HandoffManifest {
        HandoffManifest {
            schema_version: SCHEMA_VERSION,
            task_id: "task_test".into(),
            execution_id: "exec_test".into(),
            migration_id: "migration_test".into(),
            source_platform: "macos-aarch64".into(),
            image_digest: format!("sha256:{}", "a".repeat(64)),
            agent_id: "opencode".into(),
            agent_version: "2.5.1".into(),
            files,
            deleted_paths,
        }
    }

    #[test]
    fn verifies_content_by_full_sha256_and_size() {
        let entry = file_entry("src/main.rs", b"trusted bytes", true);
        assert!(verify_content(&entry, b"trusted bytes").is_ok());
        assert!(matches!(
            verify_content(&entry, b"different bytes"),
            Err(ValidationError::ContentSizeMismatch { .. })
        ));
        let mut same_size = entry.clone();
        same_size.sha256 = format!("sha256:{}", "b".repeat(64));
        assert!(matches!(
            verify_content(&same_size, b"trusted bytes"),
            Err(ValidationError::ContentHashMismatch { .. })
        ));
    }

    #[test]
    fn rejects_absolute_traversal_windows_and_alias_paths() {
        for path in [
            "/etc/passwd",
            "../secret",
            "src/../../secret",
            "C:/secret",
            "src\\secret",
            "src//file",
            "src/./file",
        ] {
            let value = manifest(vec![file_entry(path, b"x", false)], vec![]);
            assert!(
                matches!(
                    value.validate(ValidationLimits::default()),
                    Err(ValidationError::InvalidPath(_))
                ),
                "{path}"
            );
        }
        let value = manifest(
            vec![
                file_entry("Src/File", b"x", false),
                file_entry("src/file", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            value.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));
    }

    #[test]
    fn rejects_invalid_digest_and_oversized_package() {
        let mut value = manifest(vec![file_entry("file", b"x", false)], vec![]);
        value.files[0].sha256 = "fnv1a:1234".into();
        assert!(matches!(
            value.validate(ValidationLimits::default()),
            Err(ValidationError::InvalidDigest(_))
        ));

        let value = manifest(
            vec![
                file_entry("a", b"123", false),
                file_entry("b", b"456", false),
            ],
            vec![],
        );
        let limits = ValidationLimits {
            max_total_size: 5,
            ..ValidationLimits::default()
        };
        assert!(matches!(
            value.validate(limits),
            Err(ValidationError::PackageTooLarge { .. })
        ));
    }

    #[test]
    fn canonical_digest_is_independent_of_entry_order() {
        let a = file_entry("a", b"a", false);
        let b = file_entry("b", b"b", false);
        let first = manifest(
            vec![a.clone(), b.clone()],
            vec!["gone/z".into(), "gone/a".into()],
        );
        let second = manifest(vec![b, a], vec!["gone/a".into(), "gone/z".into()]);
        assert_eq!(first.digest().unwrap(), second.digest().unwrap());
    }

    #[test]
    fn rejects_duplicate_deleted_and_present_paths() {
        let value = manifest(vec![file_entry("same", b"x", false)], vec!["same".into()]);
        assert!(matches!(
            value.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));
    }

    #[test]
    fn collects_nested_files_and_rejects_symlinks() {
        let root = std::env::temp_dir().join(format!("eb-handoff-collect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
        std::fs::write(root.join("README"), b"read me").unwrap();
        let entries = collect_file_entries(&root, ValidationLimits::default()).unwrap();
        assert_eq!(entries.iter().map(|entry| entry.path.as_str()).collect::<Vec<_>>(), vec!["README", "src/main.rs"]);
        assert_eq!(entries[1].sha256, file_entry("x", b"fn main() {}", false).sha256);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("README"), root.join("link")).unwrap();
            assert!(matches!(
                collect_file_entries(&root, ValidationLimits::default()),
                Err(CollectionError::UnsupportedEntry(_))
            ));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collector_enforces_file_and_total_limits() {
        let root = std::env::temp_dir().join(format!("eb-handoff-limits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a"), b"123456").unwrap();
        let limits = ValidationLimits { max_file_size: 5, ..ValidationLimits::default() };
        assert!(matches!(
            collect_file_entries(&root, limits),
            Err(CollectionError::Validation(ValidationError::FileTooLarge { .. }))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_unicode_normalization_aliases_and_file_parent_conflicts() {
        let unicode = manifest(
            vec![
                file_entry("é/name", b"x", false),
                file_entry("e\u{301}/name", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            unicode.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));

        let hierarchy = manifest(
            vec![
                file_entry("folder", b"x", false),
                file_entry("folder/child", b"y", false),
            ],
            vec![],
        );
        assert!(matches!(
            hierarchy.validate(ValidationLimits::default()),
            Err(ValidationError::DuplicatePath(_))
        ));
    }
}
