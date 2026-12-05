use super::SymbolLanguage;
use anyhow::{Context as _, Result};
use rkyv::{Archive, Deserialize, Serialize, rancor::Error};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};

const FORMAT_VERSION: u32 = 10;

type Blob = [u8; 32];

#[derive(Clone, Default, Archive, Serialize, Deserialize)]
pub(super) struct Manifest {
    format: u32,
    pub settings: String,
    pub files: BTreeMap<String, FileRecord>,
}

impl Manifest {
    pub fn new(settings: String) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }
}

#[derive(Clone, PartialEq, Eq, Archive, Serialize, Deserialize)]
pub(super) struct FileStamp {
    modified: (u64, u32),
    size: u64,
    inode: u64,
}

impl FileStamp {
    pub fn new(entry: &worktree::Entry) -> Option<Self> {
        Self::from_metadata(entry.mtime?, entry.size, entry.inode)
    }

    pub fn from_metadata(mtime: ::fs::MTime, size: u64, inode: u64) -> Option<Self> {
        Some(Self {
            modified: mtime.to_seconds_and_nanos_for_persistence()?,
            size,
            inode,
        })
    }
}

#[derive(Clone, Archive, Serialize, Deserialize)]
pub(super) struct FileRecord {
    pub stamp: FileStamp,
    pub document: Option<DocumentRecord>,
}

#[derive(Clone, Archive, Serialize, Deserialize)]
pub(super) struct DocumentRecord {
    pub text_digest: Blob,
    pub language: SymbolLanguage,
}

pub(super) struct ArchiveDirectory {
    path: PathBuf,
    corrupt: parking_lot::Mutex<BTreeSet<Blob>>,
    _lease: File,
}

impl ArchiveDirectory {
    pub fn open(project: &Path) -> Result<Self> {
        let project = project.canonicalize()?;
        let create = || {
            let root = project.join(".tree-sitter");
            ensure_directory(&root)?;
            write_ignore(&root, "/.gitignore\n/zed-symbols/\n")?;
            let storage = root.join("zed-symbols");
            ensure_directory(&storage)?;
            write_ignore(&storage, "*\n")?;
            let lease = prepare_storage(&storage)?;
            Ok::<_, anyhow::Error>((storage, lease))
        };
        let (storage, lease) = match create() {
            Ok(result) => result,
            Err(error) => {
                log::info!(
                    "Project Tree-sitter directory unavailable at {}: {error:#}",
                    project.display()
                );
                let key = Sha256::digest(project.as_os_str().as_encoded_bytes());
                let storage = paths::temp_dir().join("tree-sitter").join(hex(&key));
                fs::create_dir_all(&storage).with_context(|| {
                    format!("Creating index at {} after {error:#}", storage.display())
                })?;
                let lease = prepare_storage(&storage)?;
                (storage, lease)
            }
        };
        let archive = Self {
            path: storage,
            corrupt: parking_lot::Mutex::new(BTreeSet::new()),
            _lease: lease,
        };
        log::info!("Tree-sitter symbol archive at {}", archive.path.display());
        Ok(archive)
    }

    pub fn lock(&self) -> Result<File> {
        let lock = open_lock(&self.path.join("index.lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    pub fn reuse_or_collect(&self, existing: Option<&Manifest>) -> Result<()> {
        // An older generation can still be in use by another process.
        if self._lease.try_lock().is_ok() {
            let result = (|| {
                let mut retained = BTreeSet::new();
                if let Some(existing) = existing {
                    retained.extend(
                        existing
                            .files
                            .values()
                            .filter_map(|file| Some(hex(&file.document.as_ref()?.text_digest))),
                    );
                }
                for entry in fs::read_dir(self.path.join("blobs"))? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let name = name.to_str().unwrap_or_default();
                    if name.len() != 64
                        || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
                        || !entry.file_type()?.is_file()
                        || retained.contains(name)
                    {
                        continue;
                    }
                    fs::remove_file(entry.path())?;
                }
                Ok::<_, anyhow::Error>(())
            })();
            self._lease.unlock()?;
            if let Err(error) = result {
                log::warn!(
                    "Cleaning up Tree-sitter archive {}: {error:#}",
                    self.path.display()
                );
            }
        }
        self._lease.lock_shared()?;
        Ok(())
    }

    pub fn needs_repair(&self) -> bool {
        !self.corrupt.lock().is_empty()
    }

    pub fn copy_repairs(&self, old: &Self) {
        if self.path == old.path {
            self.corrupt
                .lock()
                .extend(old.corrupt.lock().iter().copied());
        }
    }

    pub fn manifest(&self) -> Result<Manifest> {
        let path = self.path.join("manifest.rkyv");
        match read_archive(&path) {
            Ok(bytes) => {
                let length = bytes
                    .len()
                    .checked_sub(32)
                    .context("Missing symbol manifest checksum")?;
                let (payload, checksum) = bytes.split_at(length);
                anyhow::ensure!(
                    &Sha256::digest(payload)[..] == checksum,
                    "Invalid symbol manifest checksum"
                );
                let manifest = rkyv::from_bytes::<Manifest, Error>(payload)?;
                anyhow::ensure!(
                    manifest.format == FORMAT_VERSION,
                    "Unsupported index format"
                );
                Ok(manifest)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Manifest::default()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn contains_document(&self, record: &DocumentRecord) -> bool {
        !self.corrupt.lock().contains(&record.text_digest)
            && ensure_regular_if_present(&self.blob_path(&record.text_digest))
                .is_ok_and(|exists| exists)
    }

    pub fn source_text(&self, digest: &Blob) -> Result<Arc<str>> {
        Ok(String::from_utf8(self.read_blob(digest)?)?.into())
    }

    pub fn store_source(&self, language: SymbolLanguage, text: &str) -> Result<DocumentRecord> {
        Ok(DocumentRecord {
            text_digest: self.store_blob(text.as_bytes())?,
            language,
        })
    }

    pub fn store_manifest(&self, mut manifest: Manifest) -> Result<Manifest> {
        manifest.format = FORMAT_VERSION;
        let mut bytes = rkyv::to_bytes::<Error>(&manifest)?;
        let checksum = Sha256::digest(&bytes);
        bytes.extend_from_slice(&checksum);
        let path = self.path.join("manifest.rkyv");
        if !read_archive(&path).is_ok_and(|existing| existing.as_slice() == bytes.as_ref()) {
            atomic_write(&path, &bytes)?;
        }
        self.corrupt.lock().clear();
        Ok(manifest)
    }

    fn read_blob(&self, blob: &Blob) -> Result<Vec<u8>> {
        let result = (|| {
            let bytes = read_archive(&self.blob_path(blob))?;
            let actual: Blob = Sha256::digest(&bytes).into();
            anyhow::ensure!(actual == *blob, "Invalid Tree-sitter archive checksum");
            Ok(bytes)
        })();
        if result.is_err() {
            self.corrupt.lock().insert(*blob);
        }
        result
    }

    #[cfg(test)]
    pub(super) fn path_for_test(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(super) fn corrupt_for_test(&self, record: &DocumentRecord) -> Result<()> {
        fs::write(self.blob_path(&record.text_digest), b"invalid archive")?;
        Ok(())
    }

    fn blob_path(&self, blob: &Blob) -> PathBuf {
        self.path.join("blobs").join(hex(blob))
    }

    fn store_blob(&self, bytes: &[u8]) -> Result<Blob> {
        let id = Sha256::digest(bytes).into();
        let path = self.blob_path(&id);
        if !ensure_regular_if_present(&path)?
            || !read_archive(&path).is_ok_and(|existing| existing == bytes)
        {
            atomic_write(&path, bytes)?;
        }
        Ok(id)
    }
}

fn prepare_storage(path: &Path) -> Result<File> {
    let blobs = path.join("blobs");
    ensure_directory(&blobs)?;
    drop(tempfile::NamedTempFile::new_in(path)?);
    drop(tempfile::NamedTempFile::new_in(blobs)?);
    let lock = open_lock(&path.join("index.lock"))?;
    drop(lock);
    open_lock(&path.join("readers.lock"))
}

fn open_lock(path: &Path) -> Result<File> {
    ensure_regular_if_present(path)?;
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn ensure_directory(path: &Path) -> Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            anyhow::ensure!(
                fs::symlink_metadata(path)?.is_dir(),
                "Invalid index directory {}",
                path.display()
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn ensure_regular_if_present(path: &Path) -> std::io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "Invalid index file type",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn read_archive(path: &Path) -> std::io::Result<Vec<u8>> {
    ensure_regular_if_present(path)?;
    fs::read(path)
}

fn write_ignore(path: &Path, rules: &str) -> Result<()> {
    let path = path.join(".gitignore");
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            file.write_all(rules.as_bytes())?;
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Missing index directory")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
