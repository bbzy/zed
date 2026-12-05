use anyhow::{Context as _, Result};
use language::symbol_index::{Document, SymbolLanguage};
use rkyv::{Archive, Deserialize, Serialize, rancor::Error};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};

const FORMAT_VERSION: u32 = 9;

type Blob = [u8; 32];

#[derive(Clone, Default, Archive, Serialize, Deserialize)]
pub(super) struct Manifest {
    format: u32,
    pub settings: String,
    pub files: BTreeMap<String, FileRecord>,
    shards: BTreeMap<u16, Blob>,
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
    blob: Blob,
    pub source_words: Option<Arc<[String]>>,
    pub text_digest: [u8; 32],
    pub language: SymbolLanguage,
    pub includes: Vec<String>,
    pub package: String,
    pub bases: Vec<(String, String)>,
    pub aliased_imports: Vec<String>,
    declarations: Vec<String>,
    references: Vec<String>,
}

#[derive(Default, Archive, Serialize, Deserialize)]
struct Postings {
    declarations: Vec<String>,
    references: Vec<String>,
}

type Shard = BTreeMap<String, Postings>;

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
                    retained.extend(existing.shards.values().map(|blob| hex(blob)));
                    retained.extend(
                        existing
                            .files
                            .values()
                            .filter_map(|file| Some(hex(&file.document.as_ref()?.blob))),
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
        (record.source_words.is_none() || record.blob == record.text_digest)
            && !self.corrupt.lock().contains(&record.blob)
            && ensure_regular_if_present(&self.blob_path(&record.blob)).is_ok_and(|exists| exists)
    }

    pub fn document(&self, record: &DocumentRecord, path: Option<String>) -> Result<Arc<Document>> {
        let result = (|| {
            let bytes = self.read_blob(&record.blob)?;
            let mut document = rkyv::from_bytes::<Document, Error>(&bytes)?;
            document.path = path;
            anyhow::ensure!(
                document.language == record.language,
                "Indexed language changed"
            );
            anyhow::ensure!(
                document.valid_archive(),
                "Invalid Tree-sitter document positions"
            );
            Ok(Arc::new(document))
        })();
        if result.is_err() {
            self.corrupt.lock().insert(record.blob);
        }
        result
    }

    pub fn source_text(&self, digest: &Blob) -> Result<Arc<str>> {
        Ok(String::from_utf8(self.read_blob(digest)?)?.into())
    }

    pub fn store_source(&self, language: SymbolLanguage, text: &str) -> Result<DocumentRecord> {
        let blob = self.store_blob(text.as_bytes())?;
        Ok(DocumentRecord {
            blob,
            text_digest: blob,
            source_words: Some(super::source_words(text)),
            language,
            includes: Vec::new(),
            package: String::new(),
            bases: Vec::new(),
            aliased_imports: Vec::new(),
            declarations: Vec::new(),
            references: Vec::new(),
        })
    }

    pub fn store_document(&self, document: &Document) -> Result<DocumentRecord> {
        let bytes = rkyv::to_bytes::<Error>(document)?;
        let declarations = document
            .symbols
            .iter()
            .map(|symbol| symbol.name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let references = document
            .occurrences
            .iter()
            .map(|occurrence| occurrence.name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        Ok(DocumentRecord {
            blob: self.store_blob(&bytes)?,
            source_words: None,
            text_digest: Sha256::digest(document.text.as_bytes()).into(),
            language: document.language,
            includes: document.includes.clone(),
            package: document.package.clone(),
            bases: document.bases.clone(),
            aliased_imports: document
                .imports
                .iter()
                .filter(|import| !import.wildcard && !import.alias.is_empty())
                .map(|import| import.path.clone())
                .collect(),
            declarations,
            references,
        })
    }

    pub fn store_manifest(
        &self,
        mut manifest: Manifest,
        old: Option<&Manifest>,
    ) -> Result<Manifest> {
        let mut dirty = BTreeSet::new();
        if let Some(old) = old {
            manifest.shards = old.shards.clone();
            for (path, before) in &old.files {
                let before = before.document.as_ref();
                let after = manifest
                    .files
                    .get(path)
                    .and_then(|record| record.document.as_ref());
                if before.map(|record| record.blob) != after.map(|record| record.blob) {
                    dirty.extend(
                        before
                            .into_iter()
                            .chain(after)
                            .flat_map(DocumentRecord::shard_keys),
                    );
                }
            }
            for (path, after) in &manifest.files {
                if !old.files.contains_key(path) {
                    dirty.extend(after.document.iter().flat_map(DocumentRecord::shard_keys));
                }
            }
            for (key, blob) in &old.shards {
                if self.corrupt.lock().contains(blob)
                    || !ensure_regular_if_present(&self.blob_path(blob)).unwrap_or(false)
                {
                    dirty.insert(*key);
                }
            }
        } else {
            dirty.extend(
                manifest
                    .files
                    .values()
                    .flat_map(|record| record.document.iter().flat_map(DocumentRecord::shard_keys)),
            );
        }
        let mut shards = BTreeMap::<u16, Shard>::new();
        if !dirty.is_empty() {
            for (path, record) in &manifest.files {
                let Some(document) = &record.document else {
                    continue;
                };
                for (names, references) in [
                    (&document.declarations, false),
                    (&document.references, true),
                ] {
                    for name in names {
                        let key = shard_key(name);
                        if dirty.contains(&key) {
                            let postings = shards
                                .entry(key)
                                .or_default()
                                .entry(name.clone())
                                .or_default();
                            if references {
                                postings.references.push(path.clone());
                            } else {
                                postings.declarations.push(path.clone());
                            }
                        }
                    }
                }
            }
        }
        for key in dirty {
            if let Some(shard) = shards.remove(&key) {
                let bytes = rkyv::to_bytes::<Error>(&shard)?;
                manifest.shards.insert(key, self.store_blob(&bytes)?);
            } else {
                manifest.shards.remove(&key);
            }
        }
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

    pub fn postings(
        &self,
        manifest: &Manifest,
        name: &str,
        prefix: bool,
        references: bool,
    ) -> Result<Vec<String>> {
        let key = shard_key(name);
        let keys = if !prefix || name.len() >= 2 {
            key..=key
        } else if name.is_empty() {
            0..=u16::MAX
        } else {
            key..=(key | 255)
        };
        let mut postings = Vec::new();
        for (_, blob) in manifest.shards.range(keys) {
            let bytes = self.read_blob(blob)?;
            let shard = rkyv::access::<ArchivedShard, Error>(&bytes).inspect_err(|_| {
                self.corrupt.lock().insert(*blob);
            })?;
            if prefix {
                for (key, found) in shard
                    .iter()
                    .filter(|(key, _)| key.as_str().starts_with(name))
                {
                    let _ = key;
                    postings.extend(
                        found
                            .declarations
                            .iter()
                            .map(|path| path.as_str().to_owned()),
                    );
                }
            } else if let Some(found) = shard.get(name) {
                let paths = if references {
                    &found.references
                } else {
                    &found.declarations
                };
                postings.extend(paths.iter().map(|path| path.as_str().to_owned()));
            }
        }
        Ok(postings)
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
        fs::write(self.blob_path(&record.blob), b"invalid archive")?;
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

impl DocumentRecord {
    pub fn for_queries(&self) -> Self {
        Self {
            blob: self.blob,
            source_words: None,
            text_digest: self.text_digest,
            language: self.language,
            includes: self.includes.clone(),
            package: self.package.clone(),
            bases: self.bases.clone(),
            aliased_imports: self.aliased_imports.clone(),
            declarations: Vec::new(),
            references: Vec::new(),
        }
    }

    fn shard_keys(&self) -> impl Iterator<Item = u16> + '_ {
        self.declarations
            .iter()
            .chain(&self.references)
            .map(|name| shard_key(name))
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

type ArchivedShard = <Shard as Archive>::Archived;

fn shard_key(name: &str) -> u16 {
    let mut key = [0; 2];
    let len = name.len().min(key.len());
    key[..len].copy_from_slice(&name.as_bytes()[..len]);
    u16::from_be_bytes(key)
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
