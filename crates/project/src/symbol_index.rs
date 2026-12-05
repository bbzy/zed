mod archive;
mod bellevue;
mod cpp_semantics;
mod progress;

use crate::{
    Completion, CompletionResponse, CompletionSource, LocationLink, LspStore, Project, ProjectPath,
};
use crate::{
    CoreCompletion, CoreCompletionResponse,
    lsp_command::{GetCompletions, GetDeclarations, GetDefinitions, GetReferences, LspCommand},
};
use anyhow::{Context as _, Result};
use archive::{ArchiveDirectory, DocumentRecord, FileRecord, FileStamp, Manifest};
use client::TypedEnvelope;
use collections::{HashMap, HashSet};
use futures::{
    FutureExt as _,
    future::{AbortHandle, Abortable, BoxFuture, Shared, WeakShared},
};
use gpui::{App, AppContext as _, Context, Entity, FutureExt as _, Global, Priority, Task};
use language::{
    Buffer, BufferSnapshot, CodeLabel, Language, LanguageRegistry, Location, ToOffset,
    ToPointUtf16,
    language_settings::AllLanguageSettings,
    symbol_index::{Document, Index, IndexFile, IndexSource, SymbolLanguage, SymbolLocation},
};
use parking_lot::Mutex;
use progress::{IndexCounts, IndexProgress, SyntaxIndexActivity, display_file};
use rpc::{AnyProtoClient, proto};
use settings::SettingsStore;
use sha2::{Digest as _, Sha256};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeSet, VecDeque},
    fmt,
    io::{Read as _, Seek as _, SeekFrom},
    ops::Range,
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use util::{ResultExt as _, rel_path::RelPath};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffDefinitionSide {
    Base,
    Historical,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffDefinitionSource {
    pub side: DiffDefinitionSide,
    pub path: Option<ProjectPath>,
}

enum SymbolQuerySource {
    Buffer,
    Diff(Option<ProjectPath>),
}

impl DiffDefinitionSide {
    fn name(&self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Historical => "historical",
        }
    }
}

#[derive(Clone)]
pub(super) struct SymbolQueryTrace(Arc<QueryTraceState>);

struct QueryTraceState {
    id: String,
    operation: &'static str,
    role: &'static str,
    stage: Mutex<&'static str>,
    finished: AtomicBool,
    started: Instant,
}

impl SymbolQueryTrace {
    pub(super) fn new(operation: &'static str) -> Self {
        Self::with_id(
            format!("{}-{}", std::process::id(), rand::random::<u64>()),
            operation,
            "client",
        )
    }

    fn with_id(id: String, operation: &'static str, role: &'static str) -> Self {
        Self(Arc::new(QueryTraceState {
            id,
            operation,
            role,
            stage: Mutex::new("created"),
            finished: AtomicBool::new(false),
            started: Instant::now(),
        }))
    }

    pub(super) fn begin(&self, buffer: &Entity<Buffer>, position: text::PointUtf16, cx: &App) {
        if log::log_enabled!(target: "project::symbol_index", self.0.level()) {
            let buffer = buffer.read(cx);
            self.record(
                "request",
                format_args!(
                    "file={:?} position={position:?} language={:?}",
                    buffer.file().map(|file| file
                        .file_system_abs_path(cx)
                        .unwrap_or_else(|| file.full_path(cx))),
                    buffer.language().map(|language| language.name()),
                ),
            );
        } else {
            *self.0.stage.lock() = "request";
        }
    }

    pub(super) fn record(&self, stage: &'static str, details: fmt::Arguments<'_>) {
        *self.0.stage.lock() = stage;
        log::log!(target: "project::symbol_index", self.0.level(), "syntax-symbols request={} role={} operation={} stage={} elapsed_ms={} {}", self.0.id, self.0.role, self.0.operation, stage, self.0.started.elapsed().as_millis(), details);
    }

    pub(super) fn finish(&self, stage: &'static str, details: fmt::Arguments<'_>) {
        self.record(stage, details);
        self.0.finished.store(true, Ordering::Relaxed);
    }
}

impl QueryTraceState {
    fn level(&self) -> log::Level {
        if self.operation == "completions" {
            log::Level::Debug
        } else {
            log::Level::Info
        }
    }
}

impl Drop for QueryTraceState {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Relaxed) && *self.stage.get_mut() != "created" {
            log::log!(target: "project::symbol_index", self.level(), "syntax-symbols request={} role={} operation={} stage=cancelled last_stage={} elapsed_ms={}", self.id, self.role, self.operation, *self.stage.lock(), self.started.elapsed().as_millis());
        }
    }
}

const CACHE_BYTES: usize = 16 * 1024 * 1024;
const DISK_RETRY_DELAY: Duration = Duration::from_secs(1);
const REMOTE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

type ScanTask = Shared<BoxFuture<'static, Result<Entity<worktree::Worktree>, Arc<anyhow::Error>>>>;

struct SymbolScan {
    root: Arc<std::path::Path>,
    task: ScanTask,
}

type IndexTask = BoxFuture<'static, Result<Arc<ProjectIndex>, Arc<anyhow::Error>>>;
type SharedIndex = Shared<IndexTask>;
type DiskTask = BoxFuture<'static, Result<Arc<DiskIndex>, Arc<anyhow::Error>>>;

struct DiskBuild {
    generation: DiskGeneration,
    task: Shared<DiskTask>,
    obsolete: Arc<AtomicBool>,
    abort: AbortHandle,
}

impl Drop for DiskBuild {
    fn drop(&mut self) {
        if !self.obsolete.swap(true, Ordering::Relaxed) {
            self.abort.abort();
        }
    }
}

#[derive(Default)]
struct SymbolIndexBuildQueue(Arc<futures::lock::Mutex<()>>);

impl Global for SymbolIndexBuildQueue {}

#[derive(Default)]
pub(super) struct SymbolIndexStore {
    cache: Arc<Mutex<DocumentCache>>,
    pub(super) jobs: Arc<Mutex<IndexJobs>>,
    build_lock: Arc<futures::lock::Mutex<()>>,
    disk_build: Mutex<Option<DiskBuild>>,
    remote_queries: Arc<Mutex<RemoteQueries>>,
    scans: Mutex<HashMap<worktree::WorktreeId, SymbolScan>>,
    progress: Mutex<SyntaxIndexActivity>,
    progress_build: Mutex<Option<u64>>,
    refresh: Mutex<Option<Task<()>>>,
    refresh_pending: Arc<AtomicBool>,
    scope: RefCell<SymbolIndexScope>,
    scope_revision: Cell<usize>,
    remote_settings: RefCell<Option<proto::UpdateTreeSitterSettings>>,
}

impl SymbolIndexStore {
    pub(super) fn local(cx: &mut App) -> Self {
        Self {
            build_lock: cx.default_global::<SymbolIndexBuildQueue>().0.clone(),
            ..Self::default()
        }
    }
}

#[derive(Default, PartialEq, Eq)]
struct SymbolIndexScope {
    enabled_worktrees: HashSet<worktree::WorktreeId>,
}

#[derive(Default)]
pub(super) struct IndexJobs {
    pub(super) generation: usize,
    manual_refresh: HashMap<worktree::WorktreeId, bool>,
    settings_generation: usize,
    settings: Option<Arc<DiskLanguageSettings>>,
    disk: Option<Arc<DiskIndex>>,
    pending: HashMap<String, IndexJob>,
    changes: Vec<(worktree::WorktreeId, worktree::UpdatedEntriesSet)>,
}

impl IndexJobs {
    fn update_settings(&mut self, settings: DiskLanguageSettings) -> Arc<DiskLanguageSettings> {
        if let Some(previous) = &self.settings
            && previous.matches(&settings)
        {
            return previous.clone();
        }
        let settings = Arc::new(settings);
        self.settings_generation = self.settings_generation.wrapping_add(1);
        self.settings = Some(settings.clone());
        settings
    }
}

struct IndexJob {
    task: WeakShared<IndexTask>,
    ready: Weak<ProjectIndex>,
    trace_id: String,
}

struct DocumentCache {
    budget: usize,
    entries: HashMap<ProjectPath, CachedDocument>,
    bytes: usize,
    evictions: usize,
}

struct CachedDocument {
    stamp: String,
    document: Arc<Document>,
    accessed_at: Instant,
}

impl Default for DocumentCache {
    fn default() -> Self {
        Self {
            budget: CACHE_BYTES,
            entries: HashMap::default(),
            bytes: 0,
            evictions: 0,
        }
    }
}

impl DocumentCache {
    fn get(&mut self, path: &ProjectPath, stamp: &str) -> Option<Arc<Document>> {
        if self
            .entries
            .get(path)
            .is_some_and(|entry| entry.stamp != stamp)
        {
            self.remove(path);
        }
        let entry = self.entries.get_mut(path)?;
        entry.accessed_at = Instant::now();
        Some(entry.document.clone())
    }

    fn remove(&mut self, path: &ProjectPath) {
        if let Some(entry) = self.entries.remove(path) {
            self.bytes -= entry.document.memory_cost();
        }
    }

    fn insert(&mut self, path: ProjectPath, stamp: String, document: Arc<Document>) {
        self.remove(&path);
        let cost = document.memory_cost();
        if cost > self.budget {
            return;
        }
        while self.bytes + cost > self.budget {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.accessed_at)
                .map(|(path, _)| path.clone())
            else {
                return;
            };
            self.remove(&oldest);
            self.evictions += 1;
        }
        self.bytes += cost;
        self.entries.insert(
            path,
            CachedDocument {
                stamp,
                document,
                accessed_at: Instant::now(),
            },
        );
    }
}

#[derive(Default)]
struct RemoteQueries {
    active: HashMap<String, AbortHandle>,
    cancelled: VecDeque<String>,
}

struct RemoteQueryRegistration {
    queries: Arc<Mutex<RemoteQueries>>,
    trace_id: String,
}

impl Drop for RemoteQueryRegistration {
    fn drop(&mut self) {
        self.queries.lock().active.remove(&self.trace_id);
    }
}

struct RemoteQueryCancellation {
    client: AnyProtoClient,
    request: Option<proto::CancelSyntaxSymbols>,
}

impl RemoteQueryCancellation {
    fn disarm(&mut self) {
        self.request = None;
    }
}

impl Drop for RemoteQueryCancellation {
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            if let Err(error) = self.client.send(request) {
                log::warn!("Cancelling remote syntax query: {error:#}");
            }
        }
    }
}

struct IndexedFile {
    path: Option<ProjectPath>,
    document: DiskDocument,
    overlay: bool,
}

struct ProjectIndex {
    bellevue: Option<bellevue::Query>,
    files: Vec<IndexedFile>,
    source: usize,
    source_snapshot: BufferSnapshot,
    complete: bool,
    retry_disk: bool,
    disk: Arc<DiskIndex>,
}

impl ProjectIndex {
    fn text(&self, id: usize) -> Result<Arc<str>> {
        let file = self.files.get(id).context("Unknown symbol query file")?;
        file.document.text(file.path.as_ref())
    }
}

struct QueryFiles<'a> {
    project: &'a ProjectIndex,
    documents: Vec<OnceCell<Option<Arc<Document>>>>,
    paths: Vec<Option<String>>,
    ids: HashMap<(worktree::WorktreeId, &'a str), usize>,
    memory: Vec<usize>,
    failed: Cell<bool>,
    lookups: RefCell<HashMap<(String, bool, bool), Vec<usize>>>,
}

impl<'a> QueryFiles<'a> {
    fn new(project: &'a ProjectIndex) -> Self {
        let mut ids = HashMap::default();
        let mut memory = Vec::new();
        let paths = project
            .files
            .iter()
            .enumerate()
            .map(|(id, file)| {
                match (&file.document, &file.path) {
                    (DiskDocument::Archived(..), Some(path))
                        if project.disk.archives.contains_key(&path.worktree_id) =>
                    {
                        ids.insert((path.worktree_id, path.path.as_unix_str()), id);
                    }
                    _ if project.files[project.source]
                        .document
                        .language()
                        .compatible_with(file.document.language()) =>
                    {
                        memory.push(id)
                    }
                    _ => {}
                }
                index_path(file.path.as_ref())
            })
            .collect();
        Self {
            project,
            paths,
            ids,
            memory,
            documents: (0..project.files.len()).map(|_| OnceCell::new()).collect(),
            failed: Cell::new(
                project
                    .disk
                    .archives
                    .values()
                    .any(|(archive, _)| archive.needs_repair()),
            ),
            lookups: RefCell::new(HashMap::default()),
        }
    }

    fn index(&self) -> Index<'_> {
        let files = self
            .project
            .files
            .iter()
            .enumerate()
            .map(|(id, file)| {
                let language = file.document.language();
                let mut entry = IndexFile {
                    path: self.paths[id].as_deref(),
                    language,
                    deferred: matches!(file.document, DiskDocument::Source(_)),
                    includes: &[],
                    package: "",
                    bases: &[],
                };
                if let DiskDocument::Archived(_, record) = &file.document {
                    entry.includes = &record.includes;
                    entry.package = &record.package;
                    entry.bases = &record.bases;
                } else if !entry.deferred
                    && self.project.files[self.project.source]
                        .document
                        .language()
                        .compatible_with(language)
                    && let Some(document) = self.document(id)
                {
                    entry.includes = &document.includes;
                    entry.package = &document.package;
                    entry.bases = &document.bases;
                }
                entry
            })
            .collect();
        Index::from_source(self, files)
    }

    fn matches_spelling(&self, id: usize, name: &str, prefix: bool) -> bool {
        match &self.project.files[id].document {
            DiskDocument::Source(doc) => doc.matches_spelling(name, prefix),
            _ => true,
        }
    }

    fn postings(&self, name: &str, prefix: bool, references: bool) -> Vec<usize> {
        let key = (name.to_owned(), prefix, references);
        if let Some(found) = self.lookups.borrow().get(&key) {
            return found.clone();
        }

        let mut candidates = BTreeSet::new();
        for (id, (archive, manifest)) in &self.project.disk.archives {
            match archive.postings(manifest, name, prefix, references) {
                Ok(paths) => {
                    candidates.extend(
                        paths
                            .iter()
                            .filter_map(|path| self.ids.get(&(*id, path.as_str())).copied()),
                    );
                }
                Err(error) => {
                    self.failed.set(true);
                    log::warn!("Reading Tree-sitter symbol postings: {error:#}");
                }
            }
        }

        candidates.extend(self.memory.iter().copied().filter(|id| {
            self.matches_spelling(*id, name, prefix)
                && self.document(*id).is_some_and(|document| {
                    if prefix {
                        document
                            .symbols
                            .iter()
                            .any(|symbol| symbol.name.starts_with(name))
                    } else if references {
                        document
                            .occurrences
                            .iter()
                            .any(|occurrence| occurrence.name == name)
                    } else {
                        document.symbols.iter().any(|symbol| symbol.name == name)
                    }
                })
        }));
        let candidates: Vec<_> = candidates.into_iter().collect();
        self.lookups.borrow_mut().insert(key, candidates.clone());
        candidates
    }

    fn reference_files(&self, name: &str) -> BTreeSet<usize> {
        let mut result: BTreeSet<_> = self.postings(name, false, true).into_iter().collect();
        result.extend(self.postings(name, false, false));
        for (id, file) in self.project.files.iter().enumerate() {
            if !self.project.files[self.project.source]
                .document
                .language()
                .compatible_with(file.document.language())
            {
                continue;
            }
            if let DiskDocument::Source(doc) = &file.document
                && (!doc.matches_word("import", false) && !doc.matches_word("using", false)
                    || !doc.may_contain_fragment(name))
            {
                continue;
            }
            let matches_alias = match &file.document {
                DiskDocument::Archived(_, record) => record
                    .aliased_imports
                    .iter()
                    .any(|path| path.ends_with(name)),
                _ => self.document(id).is_some_and(|document| {
                    document
                        .imports
                        .iter()
                        .any(|import| !import.wildcard && import.path.ends_with(name))
                }),
            };
            if matches_alias {
                result.insert(id);
            }
        }
        result
    }
}

impl IndexSource for QueryFiles<'_> {
    fn document(&self, index: usize) -> Option<&Document> {
        let file = self.project.files.get(index)?;
        self.documents[index]
            .get_or_init(|| {
                file.document
                    .load(file.path.as_ref())
                    .inspect_err(|_| self.failed.set(true))
                    .log_err()
            })
            .as_deref()
    }

    fn may_contain(&self, index: usize, name: &str) -> bool {
        let DiskDocument::Source(source) = &self.project.files[index].document else {
            return true;
        };
        source.matches_spelling(name, false)
    }

    fn declaration_files(&self, name: &str, prefix: bool) -> Vec<usize> {
        self.postings(name, prefix, false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskGeneration {
    worktree: usize,
    settings: usize,
    languages: usize,
}

struct DiskIndex {
    bellevue: Option<bellevue::Generation>,
    generation: DiskGeneration,
    entries: HashMap<ProjectPath, DiskIndexEntry>,
    archives: HashMap<worktree::WorktreeId, (Arc<ArchiveDirectory>, Manifest)>,
    retry_after: Option<Instant>,
    failed_files: HashMap<ProjectPath, SymbolLanguage>,
    failed_grammars: HashSet<SymbolLanguage>,
    #[cfg(test)]
    source_reads: usize,
    #[cfg(test)]
    build_thread: std::thread::ThreadId,
}

#[derive(Clone)]
struct DiskIndexEntry {
    modified: Option<fs::MTime>,
    size: u64,
    inode: u64,
    document: Option<DiskDocument>,
}

#[derive(Clone)]
enum DiskDocument {
    Source(Arc<DeferredDocument>),
    Archived(Arc<ArchiveDirectory>, Arc<DocumentRecord>),
    Memory(Arc<Document>),
}

// BVSS indexes the decoded source directly. Materialize the Zed symbol document
// only when a query needs semantics absent from the bundled grammar.
struct DeferredDocument {
    kind: SymbolLanguage,
    language: Arc<Language>,
    source: DeferredSource,
    words: std::sync::OnceLock<Arc<[String]>>,
    fallback: Mutex<std::sync::Weak<Document>>,
    #[cfg(test)]
    parses: std::sync::atomic::AtomicUsize,
}

enum DeferredSource {
    Text(Arc<str>),
    Buffer(text::Rope),
    Archived(Arc<ArchiveDirectory>, [u8; 32]),
}

// A conservative prefilter for the legacy resolver. It can admit extra files;
// the resolver still verifies every symbol, import and inheritance edge.
fn source_words(text: &str) -> Arc<[String]> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect()
}

impl DeferredDocument {
    fn new(kind: SymbolLanguage, language: &Arc<Language>, source: DeferredSource) -> Self {
        Self {
            kind,
            language: language.clone(),
            source,
            words: Default::default(),
            fallback: Mutex::default(),
            #[cfg(test)]
            parses: Default::default(),
        }
    }

    fn words(&self) -> &[String] {
        self.words.get_or_init(|| match &self.source {
            DeferredSource::Text(text) => source_words(text),
            DeferredSource::Buffer(rope) => source_words(&rope.to_string()),
            DeferredSource::Archived(..) => {
                unreachable!("archive records carry a source word list")
            }
        })
    }

    fn matches_word(&self, word: &str, prefix: bool) -> bool {
        let words = self.words();
        let first = words.partition_point(|candidate| candidate.as_str() < word);
        words.get(first).is_some_and(|candidate| {
            if prefix {
                candidate.starts_with(word)
            } else {
                candidate == word
            }
        })
    }

    fn matches_spelling(&self, name: &str, prefix: bool) -> bool {
        if name.is_empty() {
            return true;
        }
        // Conversion operators can be joined across whitespace in the legacy index.
        if name.starts_with("operator") {
            return self.matches_word("operator", true);
        }
        if name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return self.matches_word(name, prefix);
        }
        self.may_contain_fragment(name)
    }

    fn may_contain_fragment(&self, name: &str) -> bool {
        let Some(word) = name
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|s| !s.is_empty())
        else {
            return true;
        };
        self.words()
            .iter()
            .any(|candidate| candidate.contains(word))
    }

    fn text(&self) -> Result<Arc<str>> {
        match &self.source {
            DeferredSource::Text(text) => Ok(text.clone()),
            DeferredSource::Buffer(rope) => Ok(rope.to_string().into()),
            DeferredSource::Archived(archive, digest) => archive.source_text(digest),
        }
    }
}

impl DiskDocument {
    fn source(kind: SymbolLanguage, language: &Arc<Language>, source: DeferredSource) -> Self {
        Self::Source(Arc::new(DeferredDocument::new(kind, language, source)))
    }

    fn archived(
        archive: &Arc<ArchiveDirectory>,
        record: &DocumentRecord,
        languages: &HashMap<SymbolLanguage, Arc<Language>>,
    ) -> Self {
        if let Some(language) = languages.get(&record.language)
            && let Some(words) = &record.source_words
        {
            let doc = DeferredDocument::new(
                record.language,
                language,
                DeferredSource::Archived(archive.clone(), record.text_digest),
            );
            doc.words.get_or_init(|| words.clone());
            Self::Source(Arc::new(doc))
        } else {
            Self::Archived(archive.clone(), Arc::new(record.for_queries()))
        }
    }

    fn text<'a>(&self, path: impl Into<Option<&'a ProjectPath>>) -> Result<Arc<str>> {
        match self {
            Self::Source(source) => source.text(),
            _ => Ok(self.load(path)?.text.clone()),
        }
    }

    fn digest(&self) -> [u8; 32] {
        match self {
            Self::Archived(_, record) => record.text_digest,
            Self::Memory(doc) => Sha256::digest(doc.text.as_bytes()).into(),
            Self::Source(source) => match &source.source {
                DeferredSource::Text(text) => Sha256::digest(text.as_bytes()).into(),
                DeferredSource::Buffer(rope) => {
                    let mut hash = Sha256::new();
                    for chunk in rope.chunks_in_range(0..rope.len()) {
                        hash.update(chunk.as_bytes());
                    }
                    hash.finalize().into()
                }
                DeferredSource::Archived(_, digest) => *digest,
            },
        }
    }

    fn load<'a>(&self, path: impl Into<Option<&'a ProjectPath>>) -> Result<Arc<Document>> {
        match self {
            Self::Source(source) => {
                let mut cached = source.fallback.lock();
                if let Some(document) = cached.upgrade() {
                    return Ok(document);
                }
                let document = index_text(&source.text()?, &source.language, path.into())?;
                *cached = Arc::downgrade(&document);
                #[cfg(test)]
                source.parses.fetch_add(1, Ordering::Relaxed);
                Ok(document)
            }
            Self::Archived(archive, record) => archive.document(record, index_path(path.into())),
            Self::Memory(document) => Ok(document.clone()),
        }
    }

    fn matches_snapshot(&self, snapshot: &BufferSnapshot, language: SymbolLanguage) -> bool {
        if self.language() != language {
            return false;
        }
        let chunks = snapshot.as_rope().chunks_in_range(0..snapshot.len());
        let mut digest = Sha256::new();
        for chunk in chunks {
            digest.update(chunk.as_bytes());
        }
        let actual: [u8; 32] = digest.finalize().into();
        actual == self.digest()
    }

    fn language(&self) -> SymbolLanguage {
        match self {
            Self::Source(source) => source.kind,
            Self::Archived(_, record) => record.language,
            Self::Memory(document) => document.language,
        }
    }
}

impl DiskIndexEntry {
    fn matches(&self, file: &worktree::Entry) -> bool {
        self.modified.is_some()
            && self.modified == file.mtime
            && self.size == file.size
            && self.inode == file.inode
    }
}

struct DiskLanguageSettings {
    global: AllLanguageSettings,
    local: Vec<(worktree::WorktreeId, Arc<RelPath>, AllLanguageSettings)>,
    modeline_lines: usize,
}

impl DiskLanguageSettings {
    fn new(cx: &App, worktrees: &[worktree::WorktreeId]) -> Self {
        let settings = cx.global::<SettingsStore>();
        let global = settings.get::<AllLanguageSettings>(None);
        let mut local: Vec<(worktree::WorktreeId, Arc<RelPath>, AllLanguageSettings)> = Vec::new();
        for (worktree, path, settings) in settings.get_all_locals::<AllLanguageSettings>() {
            if !worktrees.contains(&worktree) {
                continue;
            }
            let inherited = local
                .iter()
                .rev()
                .find_map(|(id, prefix, settings)| {
                    (*id == worktree && path.starts_with(prefix)).then_some(settings)
                })
                .unwrap_or(global);
            if !Self::same_file_types(inherited, settings) {
                local.push((worktree, path, settings.clone()));
            }
        }
        Self {
            global: global.clone(),
            local,
            modeline_lines: settings
                .raw_user_settings()
                .and_then(|settings| settings.content.modeline_lines)
                .or(settings.raw_default_settings().modeline_lines)
                .unwrap_or(5),
        }
    }

    fn same_file_types(left: &AllLanguageSettings, right: &AllLanguageSettings) -> bool {
        left.file_types.len() == right.file_types.len()
            && left.file_types.iter().all(|(name, (_, patterns))| {
                right
                    .file_types
                    .get(name)
                    .is_some_and(|(_, other)| patterns == other)
            })
    }

    fn archive_key(&self, id: worktree::WorktreeId) -> String {
        let file_types = |settings: &AllLanguageSettings| {
            let mut patterns = settings
                .file_types
                .iter()
                .map(|(name, (_, patterns))| format!("{name:?}:{patterns:?}"))
                .collect::<Vec<_>>();
            patterns.sort();
            patterns.join(",")
        };
        let mut local = self
            .local
            .iter()
            .filter(|(worktree, _, _)| *worktree == id)
            .map(|(_, path, settings)| format!("{path:?}={}", file_types(settings)))
            .collect::<Vec<_>>();
        local.sort();
        format!(
            "{:?}:{}:{}:{}",
            option_env!("ZED_COMMIT_SHA"),
            self.modeline_lines,
            file_types(&self.global),
            local.join(";")
        )
    }

    fn matches(&self, other: &Self) -> bool {
        self.modeline_lines == other.modeline_lines
            && Self::same_file_types(&self.global, &other.global)
            && self.local.len() == other.local.len()
            && self.local.iter().zip(&other.local).all(
                |((id, path, settings), (other_id, other_path, other_settings))| {
                    id == other_id
                        && path == other_path
                        && Self::same_file_types(settings, other_settings)
                },
            )
    }

    fn language(
        &self,
        languages: &Arc<LanguageRegistry>,
        path: &ProjectPath,
        full_path: &std::path::Path,
        absolute_path: &std::path::Path,
        path_style: util::paths::PathStyle,
        content: &text::Rope,
    ) -> Option<language::LanguageId> {
        if let Some(mode) =
            language::modeline::parse_modeline_from_rope(content, self.modeline_lines)
                .and_then(|settings| settings.mode)
        {
            return languages
                .available_language_for_modeline_name(&mode)
                .map(|language| language.id());
        }

        self.path_language(
            languages,
            path,
            full_path,
            absolute_path,
            path_style,
            Some(content),
        )
    }

    fn path_language(
        &self,
        languages: &Arc<LanguageRegistry>,
        path: &ProjectPath,
        full_path: &std::path::Path,
        absolute_path: &std::path::Path,
        path_style: util::paths::PathStyle,
        content: Option<&text::Rope>,
    ) -> Option<language::LanguageId> {
        let settings = self
            .local
            .iter()
            .rev()
            .find_map(|(worktree, prefix, settings)| {
                (*worktree == path.worktree_id && path.path.starts_with(prefix)).then_some(settings)
            })
            .unwrap_or(&self.global);
        languages.language_for_file_with_settings(
            path.path
                .file_name()
                .or_else(|| absolute_path.file_name().and_then(|name| name.to_str())),
            &[full_path, absolute_path],
            content,
            path_style,
            settings,
        )
    }
}

impl Project {
    pub fn completions_for_syntax_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: language::Anchor,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<Vec<CompletionResponse>>>> {
        self.is_syntax_completion_trigger(buffer, position, text, cx)
            .then(|| self.completions_with_provider(buffer, position, None, cx))
    }

    fn is_syntax_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: language::Anchor,
        text: &str,
        cx: &App,
    ) -> bool {
        if !self.supports_syntax_symbols(buffer, cx) {
            return false;
        }
        if text == "." {
            return true;
        }
        let snapshot = buffer.read(cx).snapshot();
        let mut previous = snapshot.reversed_chars_at(position);
        matches!(
            (text, previous.next(), previous.next()),
            (">", Some('>'), Some('-')) | (":", Some(':'), Some(':'))
        )
    }

    pub fn diff_definitions(
        &mut self,
        buffer: &Entity<Buffer>,
        anchor: text::Anchor,
        source: DiffDefinitionSource,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        let store = self.lsp_store.clone();
        if !store
            .read(cx)
            .symbol_source_enabled(source.path.as_ref(), cx)
            || !LspStore::supports_symbol_language(buffer, cx)
        {
            return None;
        }

        let snapshot = buffer.read(cx).snapshot();
        let offset = snapshot.try_offset_for_anchor(&anchor)?;
        let trace = SymbolQueryTrace::new("definition");
        trace.begin(buffer, offset.to_point_utf16(&snapshot), cx);
        trace.record(
            "diff_source",
            format_args!(
                "side={} file={:?} offset={offset}",
                source.side.name(),
                source.path
            ),
        );
        let buffer = buffer.clone();
        let task = store.update(cx, |store, cx| {
            if let Some((client, project_id)) = store.upstream_client() {
                if !client.supports_syntax_definition_source() {
                    return Task::ready(Err(anyhow::anyhow!(
                        "The SSH server must be updated to jump to definitions from a historical diff"
                    )));
                }

                let trace = trace.clone();
                let source_text = cx.background_spawn({
                    let snapshot = snapshot.clone();
                    async move { snapshot.text() }
                });
                let point = offset.to_point_utf16(&snapshot);
                let buffer = buffer.clone();
                let task = cx.spawn(async move |store, cx| {
                    let request = proto::GetSyntaxSymbols {
                        project_id,
                        kind: proto::get_syntax_symbols::Kind::Definition.into(),
                        trace_id: trace.0.id.clone(),
                        definition_source: Some(proto::SyntaxDefinitionSource {
                            path: source.path.as_ref().map(ProjectPath::to_proto),
                            language: snapshot.language().map_or_else(String::new, |language| {
                                language.name().as_ref().to_owned()
                            }),
                            text: source_text.await,
                            byte_offset: offset as u64,
                            side: source.side.name().into(),
                        }),
                        ..Default::default()
                    };
                    let task = cx.update(|cx| send_remote_symbol_query(client, request, trace, cx));
                    let response = task.await?;
                    let version_matches = buffer.read_with(cx, |buffer, _| {
                        buffer.version() == *snapshot.version()
                    });
                    if !version_matches {
                        return Ok(None);
                    }

                    if !response.source_definitions.is_empty() {
                        let mut links = Vec::new();
                        for range in response.source_definitions {
                            let start = usize::try_from(range.start)?;
                            let end = usize::try_from(range.end)?;
                            anyhow::ensure!(
                                start <= end
                                    && end <= snapshot.len()
                                    && snapshot.clip_offset(start, text::Bias::Left) == start
                                    && snapshot.clip_offset(end, text::Bias::Left) == end,
                                "Invalid diff definition range"
                            );
                            links.push(LocationLink {
                                origin: None,
                                target: Location {
                                    buffer: buffer.clone(),
                                    range: snapshot.anchor_before(start)..snapshot.anchor_after(end),
                                },
                            });
                        }

                        return Ok(Some(links));
                    }

                    let store = store.upgrade().context("Symbol query store was released")?;
                    let links = GetDefinitions { position: point }
                        .response_from_proto(
                            response.definitions.context("Missing remote definitions")?,
                            store,
                            buffer,
                            cx.clone(),
                        )
                        .await?;
                    Ok((!links.is_empty()).then_some(links))
                });
                return store.guard_symbol_query(task, cx);
            }

            store.local_syntax_definitions(
                &buffer,
                offset,
                false,
                SymbolQuerySource::Diff(source.path),
                trace.clone(),
                cx,
            )
        });
        let version = buffer.read(cx).version();
        Some(cx.spawn(async move |_, cx| {
            let result = task.await;
            if buffer.read_with(cx, |buffer, _| buffer.version() != version) {
                trace.finish("discarded", format_args!("reason=diff_source_changed"));
                return Ok(None);
            }

            match &result {
                Ok(locations) => trace.finish(
                    "complete",
                    format_args!(
                        "provider=syntax targets={}",
                        locations.as_ref().map_or(0, Vec::len)
                    ),
                ),
                Err(error) => {
                    trace.finish("failed", format_args!("provider=syntax error={error:#}"))
                }
            }
            result
        }))
    }

    pub(crate) fn supports_syntax_symbols(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        let store = self.lsp_store.read(cx);
        (self.is_local()
            || (self.is_via_remote_server()
                && store
                    .upstream_client()
                    .is_some_and(|(client, _)| client.supports_syntax_symbols())))
            && store.syntax_language_supported(buffer, cx)
    }
}

impl LspStore {
    fn request_remote_syntax_symbols(
        &self,
        buffer: &Entity<Buffer>,
        offset: usize,
        kind: proto::get_syntax_symbols::Kind,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<proto::GetSyntaxSymbolsResponse>> {
        let Some((client, project_id)) = self.upstream_client() else {
            return Task::ready(Err(anyhow::anyhow!(
                "Remote symbol index connection unavailable"
            )));
        };
        let source = buffer.read(cx);
        let request = proto::GetSyntaxSymbols {
            project_id,
            buffer_id: source.remote_id().into(),
            position: Some(language::proto::serialize_anchor(
                &source.anchor_before(offset),
            )),
            version: language::proto::serialize_version(&source.version()),
            kind: kind.into(),
            trace_id: trace.0.id.clone(),
            definition_source: None,
        };
        send_remote_symbol_query(client, request, trace, cx)
    }

    pub(super) async fn handle_get_syntax_symbols(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetSyntaxSymbols>,
        mut cx: gpui::AsyncApp,
    ) -> Result<proto::GetSyntaxSymbolsResponse> {
        use proto::get_syntax_symbols::Kind;
        let peer_id = envelope.original_sender_id().unwrap_or_default();
        let request = envelope.payload;
        anyhow::ensure!(
            !request.trace_id.is_empty()
                && request.trace_id.len() <= 64
                && request
                    .trace_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "Invalid symbol query trace id"
        );
        let kind = Kind::try_from(request.kind).context("Invalid symbol query kind")?;
        let operation = match kind {
            Kind::Definition => "definition",
            Kind::Declaration => "declaration",
            Kind::References => "references",
            Kind::Completions => "completions",
        };
        let trace = SymbolQueryTrace::with_id(request.trace_id.clone(), operation, "host");
        trace.record(
            "remote_request",
            format_args!("buffer_id={}", request.buffer_id),
        );
        let (abort, registration) = AbortHandle::new_pair();
        let query_registration = this.update(
            &mut cx,
            |store, _| -> Result<Option<RemoteQueryRegistration>> {
                let queries = store.symbol_index.remote_queries.clone();
                let mut pending = queries.lock();
                if let Some(position) = pending
                    .cancelled
                    .iter()
                    .position(|id| id == &request.trace_id)
                {
                    pending.cancelled.remove(position);
                    return Ok(None);
                }
                anyhow::ensure!(
                    !pending.active.contains_key(&request.trace_id),
                    "Duplicate syntax query id"
                );
                pending.active.insert(request.trace_id.clone(), abort);
                drop(pending);
                Ok(Some(RemoteQueryRegistration {
                    queries,
                    trace_id: request.trace_id.clone(),
                }))
            },
        )?;
        let Some(query_registration) = query_registration else {
            trace.finish("cancelled", format_args!("reason=cancelled_before_start"));
            return Err(anyhow::anyhow!("Syntax query cancelled before start"));
        };
        let result = Abortable::new(
            async {
                if let Some(source) = request.definition_source {
                    anyhow::ensure!(kind == Kind::Definition, "Invalid diff symbol query kind");
                    return Self::handle_diff_definition(
                        this.clone(),
                        source,
                        peer_id,
                        trace.clone(),
                        &mut cx,
                    )
                    .await;
                }

                let buffer_id = text::BufferId::new(request.buffer_id)?;
                let buffer = this.read_with(&cx, |store, cx| {
                    store.buffer_store().read(cx).get_existing(buffer_id)
                })?;
                let position = request
                    .position
                    .and_then(language::proto::deserialize_anchor)
                    .context("Invalid symbol query position")?;
                let version = language::proto::deserialize_version(&request.version);
                trace.record(
                    "buffer_sync",
                    format_args!(
                        "file={:?}",
                        buffer.read_with(&cx, |buffer, cx| buffer.file().map(|file| file
                            .file_system_abs_path(cx)
                            .unwrap_or_else(|| file.full_path(cx))))
                    ),
                );
                let executor = cx.background_executor().clone();
                buffer
                    .update(&mut cx, |buffer, _| buffer.wait_for_version(version))
                    .with_timeout(REMOTE_QUERY_TIMEOUT, &executor)
                    .await
                    .context("Timed out waiting for the syntax query buffer version")??;
                let offset = buffer
                    .read_with(&cx, |buffer, _| {
                        buffer.snapshot().try_offset_for_anchor(&position)
                    })
                    .context("Symbol query position does not resolve in the source buffer")?;
                let mut response = proto::GetSyntaxSymbolsResponse::default();
                match kind {
                    Kind::Definition | Kind::Declaration => {
                        let locations = this
                            .update(&mut cx, |store, cx| {
                                store.syntax_definitions(
                                    &buffer,
                                    offset,
                                    kind == Kind::Declaration,
                                    trace.clone(),
                                    cx,
                                )
                            })
                            .await?
                            .unwrap_or_default();
                        this.update(&mut cx, |store, cx| {
                            let version = buffer.read(cx).version();
                            if kind == Kind::Definition {
                                response.definitions = Some(GetDefinitions::response_to_proto(
                                    locations, store, peer_id, &version, cx,
                                ));
                            } else {
                                response.declarations = Some(GetDeclarations::response_to_proto(
                                    locations, store, peer_id, &version, cx,
                                ));
                            }
                        });
                    }
                    Kind::References => {
                        let locations = this
                            .update(&mut cx, |store, cx| {
                                store.syntax_references(&buffer, offset, trace.clone(), cx)
                            })
                            .await?
                            .unwrap_or_default();
                        response.references = Some(this.update(&mut cx, |store, cx| {
                            GetReferences::response_to_proto(
                                locations,
                                store,
                                peer_id,
                                &buffer.read(cx).version(),
                                cx,
                            )
                        }));
                    }
                    Kind::Completions => {
                        let responses = this
                            .update(&mut cx, |store, cx| {
                                store.syntax_completions(&buffer, offset, trace.clone(), cx)
                            })
                            .await?;
                        let mut completions = Vec::new();
                        for completion in responses
                            .into_iter()
                            .flat_map(|response| response.completions)
                        {
                            response.completion_labels.push(completion.label.text);
                            completions.push(CoreCompletion {
                                replace_range: completion.replace_range,
                                new_text: completion.new_text,
                                source: completion.source,
                            });
                        }
                        let core = CoreCompletionResponse {
                            completions,
                            is_incomplete: true,
                        };
                        response.completions = Some(this.update(&mut cx, |store, cx| {
                            GetCompletions::response_to_proto(
                                core,
                                store,
                                peer_id,
                                &buffer.read(cx).version(),
                                cx,
                            )
                        }));
                    }
                }
                anyhow::Ok(response)
            },
            registration,
        )
        .await;
        drop(query_registration);
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                trace.finish("cancelled", format_args!("reason=client_cancelled"));
                return Err(anyhow::anyhow!("Syntax query cancelled"));
            }
        };
        match &result {
            Ok(_) => trace.finish("complete", format_args!("response_ready=true")),
            Err(error) => trace.finish("failed", format_args!("error={error:#}")),
        }
        result
    }

    async fn handle_diff_definition(
        store: Entity<Self>,
        source: proto::SyntaxDefinitionSource,
        peer_id: proto::PeerId,
        trace: SymbolQueryTrace,
        cx: &mut gpui::AsyncApp,
    ) -> Result<proto::GetSyntaxSymbolsResponse> {
        let offset = usize::try_from(source.byte_offset)?;
        anyhow::ensure!(
            source.text.is_char_boundary(offset),
            "Invalid diff symbol query position"
        );
        let path = source
            .path
            .map(|path| ProjectPath::from_proto(path).context("Invalid diff source path"))
            .transpose()?;
        anyhow::ensure!(
            matches!(source.side.as_str(), "base" | "historical"),
            "Invalid diff source side"
        );
        let language = SymbolLanguage::for_name(&source.language)
            .context("Unsupported diff source language")?;
        trace.record(
            "diff_source",
            format_args!("side={} file={path:?} offset={offset}", source.side),
        );
        let language = store
            .read_with(cx, |store, _| {
                store.languages.language_for_name(language.name())
            })
            .await?;
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local_normalized(source.text.into(), language::LineEnding::Unix, cx);
            buffer.set_language(Some(language), cx);
            buffer
        });
        let locations = store
            .update(cx, |store, cx| {
                store.local_syntax_definitions(
                    &buffer,
                    offset,
                    false,
                    SymbolQuerySource::Diff(path),
                    trace.clone(),
                    cx,
                )
            })
            .await?
            .unwrap_or_default();

        Ok(store.update(cx, |store, cx| {
            let (source_locations, project_locations): (Vec<_>, Vec<_>) = locations
                .into_iter()
                .partition(|link| link.target.buffer == buffer);
            let snapshot = buffer.read(cx).snapshot();
            let source_definitions = source_locations
                .into_iter()
                .map(|link| proto::SyntaxDefinitionRange {
                    start: link.target.range.start.to_offset(&snapshot) as u64,
                    end: link.target.range.end.to_offset(&snapshot) as u64,
                })
                .collect();
            let definitions = GetDefinitions::response_to_proto(
                project_locations,
                store,
                peer_id,
                snapshot.version(),
                cx,
            );
            proto::GetSyntaxSymbolsResponse {
                definitions: Some(definitions),
                source_definitions,
                ..Default::default()
            }
        }))
    }

    pub(super) async fn handle_cancel_syntax_symbols(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::CancelSyntaxSymbols>,
        mut cx: gpui::AsyncApp,
    ) -> Result<()> {
        let id = envelope.payload.trace_id;
        anyhow::ensure!(
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "Invalid syntax cancellation id"
        );
        let abort = this.update(&mut cx, |store, _| {
            let mut queries = store.symbol_index.remote_queries.lock();
            if let Some(abort) = queries.active.get(&id) {
                return Some(abort.clone());
            }
            // Cancellation can overtake the queued background request.
            if !queries.cancelled.contains(&id) {
                if queries.cancelled.len() == 512 {
                    queries.cancelled.pop_front();
                }
                queries.cancelled.push_back(id);
            }
            None
        });
        if let Some(abort) = abort {
            abort.abort();
        }
        Ok(())
    }

    pub(super) fn syntax_language_supported(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        self.symbol_source_enabled(project_path(buffer, cx).as_ref(), cx)
            && Self::supports_symbol_language(buffer, cx)
    }

    fn supports_symbol_language(buffer: &Entity<Buffer>, cx: &App) -> bool {
        buffer.read(cx).language().is_some_and(|language| {
            SymbolLanguage::for_name(language.name().as_ref()).is_some()
                && language.grammar().is_some()
        })
    }

    fn supports_syntax_symbols(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        self.as_local().is_some() && self.syntax_language_supported(buffer, cx)
    }

    fn prepare_symbol_query(
        &self,
        buffer: &Entity<Buffer>,
        offset: usize,
        completion: bool,
        source: SymbolQuerySource,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Arc<ProjectIndex>>>> {
        let snapshot = buffer.read(cx).snapshot();
        let is_diff = matches!(&source, SymbolQuerySource::Diff(_));
        let path = match source {
            SymbolQuerySource::Buffer => project_path(buffer, cx),
            SymbolQuerySource::Diff(path) => path,
        };
        if !self.symbol_source_enabled(path.as_ref(), cx) {
            return Task::ready(Ok(None));
        }

        let cache = self.symbol_index.cache.clone();
        let validation = cx.background_spawn({
            let snapshot = snapshot.clone();
            let path = path.clone();
            async move {
                let language = snapshot
                    .language()
                    .context("No language for syntax index")?;
                // The editor already has the syntax tree for ordinary identifiers.
                // Keep the legacy position check for ambiguous punctuation and trivia.
                if let Some(kind) = SymbolLanguage::for_name(language.name().as_ref())
                    && bellevue::grammar(kind).is_some()
                    && snapshot.is_symbol_identifier(offset)
                {
                    return anyhow::Ok(Some(DiskDocument::source(
                        kind,
                        language,
                        DeferredSource::Buffer(snapshot.as_rope().clone()),
                    )));
                }
                let document = if is_diff {
                    index_text(&snapshot.text(), language, path.as_ref())?
                } else {
                    cached_buffer_document(&cache, path.as_ref(), &snapshot, language)?
                };
                let valid = if completion {
                    document.completion_context(offset).is_some()
                } else {
                    document.occurrence_at(offset).is_some()
                        || (cpp_semantic_language(
                            document.language,
                            path.as_ref().and_then(|path| path.path.extension()),
                        ) && cpp_semantics::token(&document.text, offset).is_some()
                            && !document
                                .excluded
                                .iter()
                                .any(|range| range.contains(&offset)))
                };
                anyhow::Ok(valid.then_some(DiskDocument::Memory(document)))
            }
        });
        let buffer = buffer.clone();
        cx.spawn(async move |store, cx| {
            let Some(document) = validation.await? else {
                trace.record(
                    "skipped",
                    format_args!("reason=no_identifier_at_position offset={offset}"),
                );
                return Ok(None);
            };

            let task = store.update(cx, |store, cx| {
                if buffer.read(cx).version() != *snapshot.version() {
                    return Task::ready(Ok(None));
                }

                let task = store.prepare_symbol_index(
                    &buffer,
                    path,
                    Some(document),
                    Some(trace.clone()),
                    cx,
                );
                cx.background_spawn(async move { task.await.map(Some) })
            })?;
            task.await
        })
    }

    fn symbol_worktrees(&self, cx: &App) -> Vec<(worktree::Snapshot, PathBuf)> {
        self.worktree_store()
            .read(cx)
            .worktrees()
            .filter(|worktree| {
                let worktree = worktree.read(cx);
                worktree.is_local() && self.symbol_worktree_enabled(worktree.id(), cx)
            })
            .map(|worktree| {
                let worktree = worktree.read(cx);
                (worktree.snapshot(), worktree.full_path(RelPath::empty()))
            })
            .collect()
    }

    pub(super) fn refresh_symbol_index(&self, cx: &mut Context<Self>) {
        if self.as_local().is_none() || !self.symbol_index_enabled(cx) {
            return;
        }

        let worktree_store = self.worktree_store();
        let worktree_store = worktree_store.read(cx);
        if !worktree_store.scanning_enabled() {
            return;
        }

        let opened_directory = worktree_store.worktrees().any(|worktree| {
            let worktree = worktree.read(cx);
            worktree.is_local()
                && worktree.is_visible()
                && !worktree.is_single_file()
                && self.symbol_worktree_enabled(worktree.id(), cx)
        });
        if !opened_directory && self.symbol_index.jobs.lock().settings.is_none() {
            return;
        }

        let pending = self.symbol_index.refresh_pending.clone();
        if pending.swap(true, Ordering::Relaxed) {
            return;
        }
        *self.symbol_index.refresh.lock() = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            pending.store(false, Ordering::Relaxed);
            this.update(cx, |store, cx| {
                if !store.symbol_index_enabled(cx) {
                    return;
                }

                let Some(fs) = store.symbol_index_fs() else {
                    return;
                };
                let worktrees = store.symbol_worktrees(cx);
                let mut state = store.symbol_index.jobs.lock();
                if worktrees.is_empty() {
                    let disk = state.disk.take();
                    drop(state);
                    let build = store.symbol_index.disk_build.lock().take();
                    cx.background_executor()
                        .spawn(async move {
                            drop((disk, build));
                        })
                        .detach();
                    return;
                }

                let worktree_ids = worktrees
                    .iter()
                    .map(|(tree, _)| tree.id())
                    .collect::<Vec<_>>();
                let settings = state.update_settings(DiskLanguageSettings::new(cx, &worktree_ids));
                let generation = DiskGeneration {
                    worktree: state.generation,
                    settings: state.settings_generation,
                    languages: store.languages.language_configuration_version(),
                };
                drop(store.prepare_disk_index(
                    generation,
                    &state,
                    fs,
                    store.languages.clone(),
                    settings,
                    worktrees,
                    None,
                    cx,
                ));
            })
            .ok();
        }));
    }

    pub(super) fn record_symbol_index_changes(
        &self,
        id: worktree::WorktreeId,
        entries: &worktree::UpdatedEntriesSet,
    ) {
        if self.symbol_index.scans.lock().contains_key(&id) {
            self.symbol_index
                .jobs
                .lock()
                .changes
                .push((id, entries.clone()));
        }
    }

    fn symbol_scan_tasks(
        &self,
        worktrees: &[(worktree::Snapshot, PathBuf)],
        fs: &Arc<dyn fs::Fs>,
        changes: &[(worktree::WorktreeId, worktree::UpdatedEntriesSet)],
        cx: &Context<Self>,
    ) -> Vec<(String, ScanTask)> {
        let mut scans = self.symbol_index.scans.lock();
        scans.retain(|id, scan| {
            !scan.task.peek().is_some_and(Result::is_err)
                && worktrees
                    .iter()
                    .any(|(tree, _)| tree.id() == *id && tree.abs_path() == &scan.root)
        });

        worktrees
            .iter()
            .filter(|(tree, _)| tree.root_entry().is_some_and(|entry| entry.is_dir()))
            .map(|(tree, _)| {
                let id = tree.id();
                let scan = scans.entry(id).or_insert_with(|| {
                    let root = tree.abs_path().clone();
                    let scan_root = root.clone();
                    let fs = fs.clone();
                    let task = cx
                        .spawn(async move |_, cx| {
                            let tree =
                                worktree::Worktree::local_for_symbol_index(scan_root, fs, id, cx)
                                    .await
                                    .map_err(Arc::new)?;
                            if let Some(initial_scan) = tree.read_with(cx, |tree, _| {
                                tree.as_local().map(|tree| tree.scan_complete())
                            }) {
                                initial_scan.await;
                            }
                            Ok(tree)
                        })
                        .boxed()
                        .shared();
                    SymbolScan { root, task }
                });

                let batches: Vec<_> = changes
                    .iter()
                    .filter(|(tree_id, _)| *tree_id == id)
                    .map(|(_, batch)| batch.clone())
                    .collect();
                if !batches.is_empty() {
                    let ordinary = tree.clone();
                    let previous = scan.task.clone();
                    scan.task = cx
                        .spawn(async move |_, cx| {
                            let tree = previous.await?;
                            let indexed = tree.read_with(cx, |tree, _| tree.snapshot());
                            let paths = cx
                                .background_executor()
                                .spawn_with_priority(Priority::Low, async move {
                                    let paths: HashSet<_> = batches
                                        .iter()
                                        .flat_map(|batch| {
                                            batch.iter().filter_map(|(path, _, change)| {
                                                (*change != worktree::PathChange::Loaded)
                                                    .then(|| path.clone())
                                            })
                                        })
                                        .collect();
                                    paths
                                        .into_iter()
                                        .filter(|path| {
                                            // The ordinary worktree also reports child changes.
                                            // Rescanning a retained parent would walk its whole subtree.
                                            !indexed.entry_for_path(path).is_some_and(|before| {
                                                before.is_dir()
                                                    && ordinary.entry_for_path(path).is_some_and(
                                                        |after| {
                                                            after.is_dir()
                                                                && before.inode == after.inode
                                                                && before.canonical_path
                                                                    == after.canonical_path
                                                                && before.is_ignored
                                                                    == after.is_ignored
                                                        },
                                                    )
                                            })
                                        })
                                        .collect::<Vec<_>>()
                                })
                                .await;
                            if paths.is_empty() {
                                return Ok(tree);
                            }
                            let refresh = tree.read_with(cx, |tree, _| {
                                tree.as_local()
                                    .map(|tree| tree.refresh_symbol_index_paths(paths))
                            });
                            if let Some(refresh) = refresh {
                                refresh.await;
                            }
                            Ok(tree)
                        })
                        .boxed()
                        .shared();
                }

                (tree.root_name_str().to_owned(), scan.task.clone())
            })
            .collect()
    }

    fn prepare_symbol_index(
        &self,
        source: &Entity<Buffer>,
        source_path: Option<ProjectPath>,
        source_document: Option<DiskDocument>,
        trace: Option<SymbolQueryTrace>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<ProjectIndex>>> {
        let source_snapshot = source.read(cx).snapshot();
        let overlays: HashMap<_, _> = self
            .buffer_store()
            .read(cx)
            .buffers()
            .filter_map(|buffer| {
                let path = project_path(&buffer, cx)?;
                self.symbol_worktree_enabled(path.worktree_id, cx)
                    .then(|| (path, buffer.read(cx).snapshot()))
            })
            .collect();
        let worktrees = self.symbol_worktrees(cx);
        let languages = self.languages.clone();
        let Some(fs) = self.symbol_index_fs() else {
            return Task::ready(Err(anyhow::anyhow!(
                "Syntax indexing requires the project host filesystem"
            )));
        };
        let cache = self.symbol_index.cache.clone();
        let jobs = self.symbol_index.jobs.clone();
        let mut overlay_keys: Vec<_> = overlays
            .iter()
            .map(|(path, snapshot)| {
                format!(
                    "{path:?}:{:?}:{:?}:{:?}",
                    snapshot.remote_id(),
                    snapshot.version(),
                    snapshot.language().map(|language| language.id())
                )
            })
            .collect();
        overlay_keys.sort();
        let worktree_ids: Vec<_> = worktrees
            .iter()
            .map(|(worktree, _)| worktree.id())
            .collect();
        let settings = DiskLanguageSettings::new(cx, &worktree_ids);
        let mut state = jobs.lock();
        let settings = state.update_settings(settings);
        let generation = DiskGeneration {
            worktree: state.generation,
            settings: state.settings_generation,
            languages: languages.language_configuration_version(),
        };
        let key = format!(
            "{generation:?}:{source_path:?}:{:?}:{:?}:{:?}:{overlay_keys:?}",
            source_snapshot.remote_id(),
            source_snapshot.version(),
            source_snapshot.language().map(|language| language.id())
        );
        state
            .pending
            .retain(|_, job| job.task.upgrade().is_some() || job.ready.upgrade().is_some());
        if let Some(job) = state.pending.get(&key) {
            if let Some(trace) = &trace {
                trace.record("index_join", format_args!("scan_request={}", job.trace_id));
            }
            if let Some(ready) = job.ready.upgrade()
                && !ready
                    .disk
                    .archives
                    .values()
                    .any(|(archive, _)| archive.needs_repair())
            {
                return Task::ready(Ok(ready));
            }
            if let Some(task) = job.task.upgrade().filter(|task| task.peek().is_none()) {
                return cx.background_spawn(async move {
                    task.await.map_err(|error| anyhow::anyhow!("{error:#}"))
                });
            }
        }
        let scan_trace_id = trace
            .as_ref()
            .map_or_else(String::new, |trace| trace.0.id.clone());
        let disk = self.prepare_disk_index(
            generation,
            &state,
            fs,
            languages.clone(),
            settings,
            worktrees,
            trace.clone(),
            cx,
        );
        let task: SharedIndex = {
            let jobs = jobs.clone();
            let key = key.clone();
            async move {
                let result = async {
                    let disk = disk.await.map_err(|error| anyhow::anyhow!("{error:#}"))?;
                    let source_language = source_snapshot
                        .language()
                        .context("No language for syntax index")?;
                    let source_document = match source_document {
                        Some(document) => document,
                        None => buffer_index(
                            &cache,
                            source_path.as_ref(),
                            &source_snapshot,
                            source_language,
                        )?,
                    };
                    let saved_source = source_path
                        .as_ref()
                        .and_then(|path| disk.entries.get(path))
                        .and_then(|entry| entry.document.as_ref())
                        .filter(|doc| {
                            matches!(doc, DiskDocument::Source(_))
                                && doc
                                    .matches_snapshot(&source_snapshot, source_document.language())
                        });
                    let source_kind = source_document.language();
                    let mut overlay_failed = false;
                    let mut files = vec![IndexedFile {
                        path: source_path.clone(),
                        document: saved_source.cloned().unwrap_or(source_document),
                        overlay: saved_source.is_none(),
                    }];
                    let mut seen = HashSet::default();
                    if let Some(path) = &source_path {
                        seen.insert(path.clone());
                    }
                    let mut overlays: Vec<_> = overlays.into_iter().collect();
                    overlays.sort_by(|left, right| left.0.cmp(&right.0));
                    for (path, snapshot) in overlays {
                        if !seen.insert(path.clone()) {
                            continue;
                        }

                        let disk_document = disk
                            .entries
                            .get(&path)
                            .and_then(|entry| entry.document.as_ref());
                        let language = snapshot.language().filter(|language| {
                            SymbolLanguage::for_name(language.name().as_ref()).is_some()
                                && language.grammar().is_some()
                        });
                        // An unsupported editor mode does not hide the file's symbols.
                        let detected;
                        let language = if let Some(language) = language {
                            language
                        } else if let Some(kind) = disk_document.map(DiskDocument::language) {
                            detected = languages.language_for_name(kind.name()).await?;
                            &detected
                        } else {
                            continue;
                        };
                        if let Some(kind) = SymbolLanguage::for_name(language.name().as_ref())
                            && disk_document
                                .is_some_and(|document| document.matches_snapshot(&snapshot, kind))
                        {
                            seen.remove(&path);
                            continue;
                        }
                        let document = match buffer_index(&cache, Some(&path), &snapshot, language)
                        {
                            Ok(document) => document,
                            Err(error) => {
                                log::warn!("Indexing open buffer {path:?}: {error:#}");
                                overlay_failed |=
                                    SymbolLanguage::for_name(language.name().as_ref())
                                        .is_some_and(|kind| kind.compatible_with(source_kind));
                                continue;
                            }
                        };
                        files.push(IndexedFile {
                            path: Some(path),
                            document,
                            overlay: true,
                        });
                    }

                    files.extend(disk.entries.iter().filter_map(|(path, entry)| {
                        if seen.contains(path) {
                            return None;
                        }
                        Some(IndexedFile {
                            path: Some(path.clone()),
                            document: entry.document.clone()?,
                            overlay: false,
                        })
                    }));
                    files[1..].sort_by(|left, right| left.path.cmp(&right.path));
                    if let Some(trace) = &trace {
                        trace.record(
                            "index_ready",
                            format_args!("indexed={} overlay_failed={overlay_failed}", files.len()),
                        );
                    }
                    let bellevue = disk
                        .bellevue
                        .as_ref()
                        .and_then(|generation| generation.overlay(&files, source_kind));
                    anyhow::Ok(ProjectIndex {
                        bellevue,
                        files,
                        source: 0,
                        source_snapshot,
                        complete: !overlay_failed
                            && !disk
                                .failed_files
                                .values()
                                .any(|kind| kind.compatible_with(source_kind))
                            && !disk
                                .failed_grammars
                                .iter()
                                .any(|kind| kind.compatible_with(source_kind)),
                        retry_disk: disk.retry_after.is_some() || !disk.failed_grammars.is_empty(),
                        disk,
                    })
                }
                .await
                .map(Arc::new)
                .map_err(Arc::new);
                if let Ok(index) = &result
                    && !index.retry_disk
                    && let Some(job) = jobs.lock().pending.get_mut(&key)
                {
                    job.ready = Arc::downgrade(index);
                }
                result
            }
        }
        .boxed()
        .shared();
        if let Some(weak_task) = task.downgrade() {
            state.pending.insert(
                key,
                IndexJob {
                    task: weak_task,
                    ready: Weak::new(),
                    trace_id: scan_trace_id,
                },
            );
        }
        drop(state);
        cx.background_spawn(async move { task.await.map_err(|error| anyhow::anyhow!("{error:#}")) })
    }

    fn symbol_index_enabled(&self, cx: &App) -> bool {
        self.worktree_store()
            .read(cx)
            .worktrees()
            .any(|worktree| self.symbol_worktree_enabled(worktree.read(cx).id(), cx))
    }

    fn symbol_source_enabled(&self, path: Option<&ProjectPath>, cx: &App) -> bool {
        match path {
            Some(path) => self.symbol_worktree_enabled(path.worktree_id, cx),
            None => false,
        }
    }

    pub fn symbol_worktree_enabled(&self, id: worktree::WorktreeId, cx: &App) -> bool {
        if let Some(settings) = self.symbol_index.remote_settings.borrow().as_ref() {
            return settings.enabled_worktree_ids.contains(&id.to_proto());
        }
        self.worktree_store().read(cx).tree_sitter_enabled(id)
    }

    pub fn set_symbol_worktree_enabled(
        &self,
        id: worktree::WorktreeId,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.worktree_store()
            .update(cx, |store, _| store.set_tree_sitter_enabled(id, enabled));
        self.update_symbol_index_settings(cx);
        cx.notify();
    }

    pub fn refresh_symbol_worktree(
        &self,
        id: worktree::WorktreeId,
        full: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.symbol_worktree_enabled(id, cx) {
            return;
        }
        if let Some((client, project_id)) = self.upstream_client() {
            client
                .send(proto::RefreshTreeSitterIndex {
                    project_id,
                    worktree_id: id.to_proto(),
                    full,
                })
                .log_err();
            return;
        }
        let index = &self.symbol_index;
        index.disk_build.lock().take();
        index.scans.lock().remove(&id);
        if full {
            let mut cache = index.cache.lock();
            let removed: Vec<_> = cache
                .entries
                .keys()
                .filter(|path| path.worktree_id == id)
                .cloned()
                .collect();
            for path in removed {
                cache.remove(&path);
            }
        }
        {
            let mut jobs = index.jobs.lock();
            jobs.generation = jobs.generation.wrapping_add(1);
            jobs.pending.clear();
            jobs.manual_refresh
                .entry(id)
                .and_modify(|previous| *previous |= full)
                .or_insert(full);
        }
        self.refresh_symbol_index(cx);
    }

    pub(super) async fn handle_refresh_tree_sitter_index(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RefreshTreeSitterIndex>,
        mut cx: gpui::AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |store, cx| {
            store.refresh_symbol_worktree(
                worktree::WorktreeId::from_proto(envelope.payload.worktree_id),
                envelope.payload.full,
                cx,
            );
        });
        Ok(())
    }

    pub fn apply_remote_tree_sitter_settings(
        &self,
        settings: proto::UpdateTreeSitterSettings,
        cx: &mut Context<Self>,
    ) {
        if self.as_local().is_none()
            || !self.downstream_client().is_some_and(|(client, id)| {
                !client.is_via_collab()
                    && id == proto::REMOTE_SERVER_PROJECT_ID
                    && settings.project_id == id
            })
        {
            return;
        }
        {
            let mut current = self.symbol_index.remote_settings.borrow_mut();
            // Worktree requests and live updates run independently on the server.
            if current
                .as_ref()
                .is_some_and(|current| current.revision >= settings.revision)
            {
                return;
            }
            *current = Some(settings);
        }

        self.update_symbol_index_settings(cx);
    }

    pub(super) async fn handle_update_tree_sitter_settings(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateTreeSitterSettings>,
        mut cx: gpui::AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |store, cx| {
            store.apply_remote_tree_sitter_settings(envelope.payload, cx);
        });
        Ok(())
    }

    fn guard_symbol_query<T: Default + 'static>(
        &self,
        task: Task<Result<T>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<T>> {
        let revision = self.symbol_index.scope_revision.get();
        let transferred_buffers = self.upstream_client().is_some().then(|| {
            // Target buffers can arrive before the query response has registered a waiter.
            let mut buffers = Vec::new();
            cx.subscribe(&self.buffer_store(), move |_, _, event, _| {
                if let crate::buffer_store::BufferStoreEvent::BufferAdded(buffer) = event {
                    buffers.push(buffer.clone());
                }
            })
        });
        cx.spawn(async move |store, cx| {
            let _transferred_buffers = transferred_buffers;
            let result = task.await;
            let current =
                store.read_with(cx, |store, _| store.symbol_index.scope_revision.get())?;
            if revision != current {
                return Ok(T::default());
            }

            result
        })
    }

    fn reset_symbol_index(&self, disabled: bool, cx: &mut Context<Self>) {
        let index = &self.symbol_index;
        let refresh = index.refresh.lock().take();
        index.refresh_pending.store(false, Ordering::Relaxed);
        let build = index.disk_build.lock().take();
        drop(build);
        let scans = std::mem::take(&mut *index.scans.lock());
        let disk = {
            let mut jobs = index.jobs.lock();
            jobs.settings_generation = jobs.settings_generation.wrapping_add(1);
            jobs.pending.clear();
            jobs.manual_refresh
                .retain(|id, _| self.symbol_worktree_enabled(*id, cx));
            jobs.changes.clear();
            jobs.disk.take()
        };
        for query in index.remote_queries.lock().active.values() {
            query.abort();
        }
        *index.progress_build.lock() = None;
        if self.syntax_index_progress().is_some() {
            let message = if disabled {
                "Tree-sitter indexing disabled"
            } else {
                "Tree-sitter indexing directories changed"
            }
            .to_owned();
            self.publish_syntax_index_progress(
                proto::UpdateSyntaxIndexProgress {
                    status: Some(message.clone()),
                    log_lines: vec![message],
                    ..Default::default()
                },
                self.as_local().is_none(),
                cx,
            );
        }
        drop((refresh, scans));
        cx.background_spawn(async move { drop(disk) }).detach();
    }

    pub(super) fn update_symbol_index_settings(&self, cx: &mut Context<Self>) {
        let scope = SymbolIndexScope {
            enabled_worktrees: self
                .worktree_store()
                .read(cx)
                .worktrees()
                .map(|worktree| worktree.read(cx).id())
                .filter(|id| self.symbol_worktree_enabled(*id, cx))
                .collect(),
        };
        let disabled = scope.enabled_worktrees.is_empty();
        let scope_changed = *self.symbol_index.scope.borrow() != scope;
        if scope_changed {
            let previous = self.symbol_index.scope.borrow();
            // Opening a header outside the project adds an invisible worktree.
            // Its discovery must not invalidate the query that opened it.
            let added_only_hidden = previous
                .enabled_worktrees
                .is_subset(&scope.enabled_worktrees)
                && scope
                    .enabled_worktrees
                    .difference(&previous.enabled_worktrees)
                    .all(|id| {
                        self.worktree_store()
                            .read(cx)
                            .worktree_for_id(*id, cx)
                            .is_some_and(|tree| !tree.read(cx).is_visible())
                    });
            drop(previous);
            self.symbol_index.scope.replace(scope);
            if !added_only_hidden {
                let revision = &self.symbol_index.scope_revision;
                revision.set(revision.get().wrapping_add(1));
                self.reset_symbol_index(disabled, cx);
            }
            self.refresh_symbol_index(cx);
        }

        if disabled || self.as_local().is_none() {
            return;
        }

        let jobs = &self.symbol_index.jobs;
        if jobs.lock().settings.is_none() {
            return;
        }
        let worktrees: Vec<_> = self
            .symbol_index
            .scope
            .borrow()
            .enabled_worktrees
            .iter()
            .copied()
            .collect();
        let settings = DiskLanguageSettings::new(cx, &worktrees);
        let changed = {
            let mut jobs = jobs.lock();
            let previous = jobs.settings_generation;
            jobs.update_settings(settings);
            jobs.settings_generation != previous
        };
        if changed {
            self.refresh_symbol_index(cx);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn syntax_index_build_lock_for_test(&self) -> Arc<futures::lock::Mutex<()>> {
        self.symbol_index.build_lock.clone()
    }

    pub fn syntax_index_progress(&self) -> Option<(u64, Option<u64>)> {
        self.symbol_index.progress.lock().progress
    }

    pub fn syntax_index_status(&self) -> Option<String> {
        self.symbol_index.progress.lock().status.clone()
    }

    pub fn syntax_index_log_since(&self, cursor: u64) -> (Range<u64>, bool, Vec<String>) {
        self.symbol_index.progress.lock().log_since(cursor)
    }

    pub fn clear_syntax_index_log(&self, cx: &mut Context<Self>) {
        self.symbol_index.progress.lock().clear();
        cx.emit(crate::LspStoreEvent::SyntaxIndexProgressChanged);
    }

    pub(super) fn syntax_index_disconnected(&self, cx: &mut Context<Self>) {
        if self.syntax_index_progress().is_some() {
            let message = "Tree-sitter indexing interrupted by remote disconnect".to_owned();
            self.publish_syntax_index_progress(
                proto::UpdateSyntaxIndexProgress {
                    status: Some(message.clone()),
                    log_lines: vec![message],
                    ..Default::default()
                },
                true,
                cx,
            );
        }
    }

    fn publish_syntax_index_progress(
        &self,
        mut update: proto::UpdateSyntaxIndexProgress,
        upstream: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.symbol_index.progress.lock().apply(&update) {
            return;
        }

        if !upstream && let Some((client, project_id)) = self.downstream_client() {
            update.project_id = project_id;
            if project_id != proto::REMOTE_SERVER_PROJECT_ID {
                update.status = None;
                update.log_lines.clear();
            }

            client.send(update).log_err();
        }

        cx.emit(crate::LspStoreEvent::SyntaxIndexProgressChanged);
    }

    pub(super) async fn handle_syntax_index_progress(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateSyntaxIndexProgress>,
        mut cx: gpui::AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |store, cx| {
            if store.upstream_client().is_some() && store.symbol_index_enabled(cx) {
                store.publish_syntax_index_progress(envelope.payload, true, cx);
            }
        });
        Ok(())
    }

    fn prepare_disk_index(
        &self,
        generation: DiskGeneration,
        state: &IndexJobs,
        fs: Arc<dyn fs::Fs>,
        languages: Arc<LanguageRegistry>,
        settings: Arc<DiskLanguageSettings>,
        mut worktrees: Vec<(worktree::Snapshot, PathBuf)>,
        trace: Option<SymbolQueryTrace>,
        cx: &Context<Self>,
    ) -> Shared<DiskTask> {
        let previous = state.disk.clone();
        if let Some(disk) = previous.as_ref().filter(|disk| {
            disk.generation == generation
                && !disk
                    .archives
                    .values()
                    .any(|(archive, _)| archive.needs_repair())
                && disk.retry_after.is_none_or(|retry| Instant::now() < retry)
                && !disk
                    .failed_grammars
                    .iter()
                    .any(|kind| languages.has_loaded_grammar(kind.name()))
        }) {
            return futures::future::ready(Ok(disk.clone())).boxed().shared();
        }

        let mut pending = self.symbol_index.disk_build.lock();
        if let Some(task) = pending
            .as_ref()
            .filter(|build| {
                build.generation.settings == generation.settings
                    && build.generation.languages == generation.languages
                    && !build.obsolete.load(Ordering::Relaxed)
            })
            .map(|build| build.task.clone())
            .filter(|task| task.peek().is_none())
        {
            return task;
        }

        let jobs = self.symbol_index.jobs.clone();
        let build_lock = self.symbol_index.build_lock.clone();
        let use_blocking_worker = !fs.is_fake();
        let (progress_tx, progress_rx) = async_channel::bounded(8);
        let build_id = rand::random::<u64>();
        *self.symbol_index.progress_build.lock() = Some(build_id);
        let superseded = self.syntax_index_progress().is_some();
        cx.spawn(async move |this, cx| {
            while let Ok(progress) = progress_rx.recv().await {
                if this
                    .update(cx, |store, cx| {
                        if *store.symbol_index.progress_build.lock() == Some(build_id) {
                            store.publish_syntax_index_progress(progress, false, cx);
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            this.update(cx, |store, cx| {
                if *store.symbol_index.progress_build.lock() == Some(build_id)
                    && store.syntax_index_progress().is_some()
                {
                    let message = "Tree-sitter indexing interrupted".to_owned();
                    store.publish_syntax_index_progress(
                        proto::UpdateSyntaxIndexProgress {
                            status: Some(message.clone()),
                            log_lines: vec![message],
                            ..Default::default()
                        },
                        false,
                        cx,
                    );
                }
            })
            .log_err();
        })
        .detach();

        let mut manual_refresh = state.manual_refresh.clone();
        let mut changes = state.changes.clone();
        let mut scans = self.symbol_scan_tasks(&worktrees, &fs, &changes, cx);
        let obsolete = Arc::new(AtomicBool::new(false));
        let obsolete_for_worker = obsolete.clone();
        let (abort, cancellation) = AbortHandle::new_pair();
        let (sender, receiver) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let run = async {
                let mut generation = generation;
                let mut previous = previous;
                let mut progress = IndexProgress::new(progress_tx);
                if superseded {
                    progress.log("Previous Tree-sitter index build superseded");
                }
                progress.log("Tree-sitter indexing started");
                loop {
                    for (name, scan) in scans {
                        if scan.peek().is_none() {
                            progress
                                .phase(format!("Waiting for directory scan: {name}"))
                                .await;
                        }
                        let tree = scan.await?;
                        let snapshot = tree.read_with(cx, |tree, _| tree.snapshot());
                        if let Some((original, _)) = worktrees
                            .iter_mut()
                            .find(|(tree, _)| tree.id() == snapshot.id())
                        {
                            *original = snapshot;
                        }
                    }
                    let consumed = changes.len();
                    let build = {
                        let fs = fs.clone();
                        let languages = languages.clone();
                        let settings = settings.clone();
                        let trace = trace.clone();
                        let obsolete = obsolete_for_worker.clone();
                        let lock = build_lock.clone();
                        let refresh = manual_refresh.clone();
                        async move {
                            let _guard = lock.lock().await;
                            let mut changed = HashSet::default();
                            for (worktree_id, batch) in changes {
                                changed.extend(batch.iter().filter_map(|(path, _, change)| {
                                    (*change != worktree::PathChange::Loaded).then(|| ProjectPath {
                                        worktree_id,
                                        path: path.clone(),
                                    })
                                }));
                            }
                            let disk = build_disk_index(
                                &*fs,
                                &languages,
                                &settings,
                                &worktrees,
                                previous.as_deref(),
                                generation,
                                trace.as_ref(),
                                &mut progress,
                                &obsolete,
                                &changed,
                                &refresh,
                            )
                            .await;
                            (disk.map(Arc::new), progress)
                        }
                    };
                    let (disk, next_progress) = cx
                        .background_executor()
                        .spawn_with_priority(Priority::Low, async move {
                            if use_blocking_worker {
                                smol::unblock(move || smol::block_on(build)).await
                            } else {
                                build.await
                            }
                        })
                        .await;
                    progress = next_progress;
                    let disk = disk
                        .ok_or_else(|| Arc::new(anyhow::anyhow!("Syntax index build cancelled")))?;
                    let next = this
                        .update(cx, |store, cx| {
                            let mut jobs = jobs.lock();
                            if obsolete_for_worker.load(Ordering::Relaxed)
                                || jobs.settings_generation != generation.settings
                                || languages.language_configuration_version()
                                    != generation.languages
                            {
                                return Err(Arc::new(anyhow::anyhow!(
                                    "Syntax index settings changed during the scan"
                                )));
                            }
                            for id in manual_refresh.keys() {
                                jobs.manual_refresh.remove(id);
                            }
                            manual_refresh.clear();
                            let processed: Vec<_> = jobs.changes.drain(..consumed).collect();
                            cx.background_spawn(async move { drop(processed) }).detach();
                            if jobs.generation == generation.worktree {
                                let replaced = jobs.disk.replace(disk.clone());
                                obsolete_for_worker.store(true, Ordering::Relaxed);
                                cx.background_spawn(async move { drop(replaced) }).detach();
                                return Ok(None);
                            }
                            generation.worktree = jobs.generation;
                            let changes = jobs.changes.clone();
                            drop(jobs);
                            let trees = store.symbol_worktrees(cx);
                            let scans = store.symbol_scan_tasks(&trees, &fs, &changes, cx);
                            Ok(Some((trees, scans, changes)))
                        })
                        .map_err(Arc::new)??;
                    let Some((trees, next_scans, next_changes)) = next else {
                        progress
                            .complete(
                                disk.retry_after.is_some() || !disk.failed_grammars.is_empty(),
                            )
                            .await;
                        return Ok(disk);
                    };
                    changes = next_changes;
                    worktrees = trees;
                    scans = next_scans;
                    previous = Some(disk);
                    progress
                        .phase("Checking changes received during indexing")
                        .await;
                }
            };
            let result = Abortable::new(run, cancellation)
                .await
                .unwrap_or_else(|_| Err(Arc::new(anyhow::anyhow!("Syntax index build cancelled"))));
            obsolete_for_worker.store(true, Ordering::Relaxed);
            let _ = sender.send(result);
        })
        .detach();
        let task = async move {
            receiver
                .await
                .map_err(|error| Arc::new(anyhow::Error::from(error)))?
        }
        .boxed()
        .shared();
        *pending = Some(DiskBuild {
            generation,
            task: task.clone(),
            obsolete,
            abort,
        });
        task
    }

    pub(super) fn syntax_definitions(
        &self,
        buffer: &Entity<Buffer>,
        offset: usize,
        declarations: bool,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LocationLink>>>> {
        if !self.symbol_source_enabled(project_path(buffer, cx).as_ref(), cx) {
            return Task::ready(Ok(None));
        }
        if self.upstream_client().is_some() {
            let kind = if declarations {
                proto::get_syntax_symbols::Kind::Declaration
            } else {
                proto::get_syntax_symbols::Kind::Definition
            };
            let point = offset.to_point_utf16(&buffer.read(cx).snapshot());
            let task = self.request_remote_syntax_symbols(buffer, offset, kind, trace.clone(), cx);
            let buffer = buffer.clone();
            let task = cx.spawn(async move |store, cx| {
                let response = task.await?;
                let store = store.upgrade().context("Symbol query store was released")?;
                let locations = if declarations {
                    GetDeclarations { position: point }
                        .response_from_proto(
                            response
                                .declarations
                                .context("Missing remote declarations")?,
                            store,
                            buffer,
                            cx.clone(),
                        )
                        .await?
                } else {
                    GetDefinitions { position: point }
                        .response_from_proto(
                            response.definitions.context("Missing remote definitions")?,
                            store,
                            buffer,
                            cx.clone(),
                        )
                        .await?
                };
                trace.record(
                    "remote_decoded",
                    format_args!("targets={}", locations.len()),
                );
                Ok((!locations.is_empty()).then_some(locations))
            });
            return self.guard_symbol_query(task, cx);
        }
        self.local_syntax_definitions(
            buffer,
            offset,
            declarations,
            SymbolQuerySource::Buffer,
            trace,
            cx,
        )
    }

    fn local_syntax_definitions(
        &self,
        buffer: &Entity<Buffer>,
        offset: usize,
        declarations: bool,
        source: SymbolQuerySource,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<LocationLink>>>> {
        if self.as_local().is_none() || !Self::supports_symbol_language(buffer, cx) {
            trace.record(
                "skipped",
                format_args!(
                    "reason=unsupported_host_buffer language={:?} local_host={}",
                    buffer.read(cx).language().map(|language| language.name()),
                    self.as_local().is_some()
                ),
            );
            return Task::ready(Ok(None));
        }
        let path = match &source {
            SymbolQuerySource::Buffer => project_path(buffer, cx),
            SymbolQuerySource::Diff(path) => path.clone(),
        };
        let host_path = path.as_ref().and_then(|path| {
            let store = self.worktree_store().read(cx);
            let tree = store.worktree_for_id(path.worktree_id, cx)?.read(cx);
            let absolute = tree.absolutize(&path.path);
            (store.fs().is_some_and(|fs| !fs.is_fake())
                && buffer.read(cx).language().is_some_and(|lang| {
                    SymbolLanguage::for_name(lang.name().as_ref()).is_some_and(|kind| {
                        cpp_semantic_language(
                            kind,
                            absolute.extension().and_then(|ext| ext.to_str()),
                        )
                    })
                }))
            .then(|| (absolute, tree.abs_path().to_path_buf()))
        });
        let is_diff = matches!(&source, SymbolQuerySource::Diff(_));
        let task = self.prepare_symbol_query(buffer, offset, false, source, trace.clone(), cx);
        let buffer = buffer.clone();
        let task = cx.spawn(async move |project, cx| {
            let Some(prepared) = task.await? else {
                return Ok(None);
            };
            let snapshot = prepared.source_snapshot.clone();
            let resolution_trace = trace.clone();
            let cancel = bvss::CancelHandle::new();
            let _cancel_query = util::defer({
                let cancel = cancel.clone();
                move || cancel.cancel()
            });
            let (prepared, targets, archive_failed, refine) = cx
                .background_spawn(async move {
                    if prepared.complete
                        && let Some(query) = &prepared.bellevue
                        && let Ok(caret) =
                            u32::try_from(prepared.source_snapshot.offset_to_offset_utf16(offset).0)
                        && let Some(targets) =
                            query.targets(&prepared, caret, declarations, &cancel)
                    {
                        if !is_diff || targets.iter().all(|(id, _, _)| *id == prepared.source) {
                            return (prepared.clone(), targets, false, false);
                        }
                    }
                    let documents = QueryFiles::new(&prepared);
                    let Some(source) = documents.document(prepared.source) else {
                        return (prepared.clone(), Vec::new(), documents.failed.get(), false);
                    };
                    let Some(occurrence) = source.occurrence_at(offset) else {
                        resolution_trace.record(
                            "symbol_unrecognized",
                            format_args!("offset={} reason=no_identifier_at_position", offset),
                        );
                        return (prepared.clone(), Vec::new(), documents.failed.get(), true);
                    };
                    resolution_trace.record(
                        "symbol",
                        format_args!(
                            "name={:?} receiver={:?} scope={:?} type_position={} arity={:?}",
                            bounded_name(&occurrence.name),
                            occurrence
                                .receiver
                                .as_ref()
                                .map(|value| bounded_name(value)),
                            source.scopes[occurrence.scope].owner,
                            occurrence.type_position,
                            occurrence.arity
                        ),
                    );
                    let index = documents.index();
                    let (mut locations, diagnostics) =
                        index.resolve_with_diagnostics(prepared.source, &occurrence);
                    resolution_trace.record(
                        "resolved",
                        format_args!("targets={} diagnostics={diagnostics:?}", locations.len()),
                    );
                    if !prepared.complete {
                        locations.retain(|location| {
                            location.document == prepared.source
                                && documents
                                    .document(location.document)
                                    .is_some_and(|file| file.symbols[location.symbol].local)
                        });
                    }
                    if is_diff
                        && locations
                            .iter()
                            .any(|location| location.document == prepared.source)
                    {
                        locations.retain(|location| location.document == prepared.source);
                    }

                    let preferred: Vec<_> = locations
                        .iter()
                        .copied()
                        .filter(|location| {
                            documents.document(location.document).is_some_and(|file| {
                                file.symbols[location.symbol].definition != declarations
                            })
                        })
                        .collect();
                    if !preferred.is_empty() {
                        locations = preferred;
                    }
                    let punctuation =
                        matches!(source.text.as_bytes().get(offset), Some(b'(' | b'['));
                    let refine = !diagnostics.conflicting_type
                        && (locations.is_empty()
                            || punctuation
                            || locations.iter().all(|loc| {
                                let symbol =
                                    &documents.document(loc.document).unwrap().symbols[loc.symbol];
                                (locations.len() > 1 && symbol.kind.is_callable())
                                    || (occurrence.arity.is_some() && symbol.kind.is_type())
                            }));
                    let targets = locations
                        .into_iter()
                        .filter_map(|location| {
                            let file = documents.document(location.document)?;
                            let symbol = file.symbols.get(location.symbol)?;
                            Some((location.document, symbol.range.clone(), file.text.clone()))
                        })
                        .collect::<Vec<_>>();
                    (prepared.clone(), targets, documents.failed.get(), refine)
                })
                .await;
            if archive_failed {
                project
                    .update(cx, |store, cx| store.refresh_symbol_index(cx))
                    .ok();
                anyhow::bail!(
                    "Tree-sitter index data could not be read. The index is being repaired."
                );
            }
            if buffer.read_with(cx, |buffer, _| buffer.version() != *snapshot.version()) {
                trace.record(
                    "discarded",
                    format_args!("reason=source_changed_during_indexing"),
                );
                return Ok(None);
            }
            let mut links = Vec::new();
            for (document, range, indexed_text) in targets {
                let file = &prepared.files[document];
                let target = if document == prepared.source {
                    buffer.clone()
                } else if let Some(path) = &file.path {
                    let task = project.update(cx, |project, cx| {
                        project
                            .buffer_store()
                            .update(cx, |buffers, cx| buffers.open_buffer(path.clone(), cx))
                    })?;
                    match task.await {
                        Ok(target) => target,
                        Err(error) => {
                            log::warn!("Opening syntax index target {path:?}: {error:#}");
                            continue;
                        }
                    }
                } else {
                    continue;
                };
                let range = target.read_with(cx, |target, _| {
                    if target.text() != indexed_text.as_ref() {
                        trace.record(
                            "target_filtered",
                            format_args!("file={:?} reason=target_content_changed", file.path),
                        );
                        return None;
                    }
                    Some(target.anchor_before(range.start)..target.anchor_after(range.end))
                });
                if let Some(range) = range {
                    trace.record("target", format_args!("file={:?} matched=true", file.path));
                    links.push(LocationLink {
                        origin: None,
                        target: Location {
                            buffer: target,
                            range,
                        },
                    });
                }
            }
            if buffer.read_with(cx, |buffer, _| buffer.version() != *snapshot.version()) {
                return Ok(None);
            }
            let links = (!links.is_empty()).then_some(links);
            let Some((path, root)) = host_path.filter(|_| refine && prepared.complete) else {
                return Ok(links);
            };
            let text = snapshot.text();
            let Some((_, word)) = cpp_semantics::token(&text, offset) else {
                return Ok(links);
            };
            let punctuation = matches!(word, "(" | "[");
            let overlays = project.read_with(cx, |store, cx| {
                let trees = store.worktree_store().read(cx);
                store
                    .buffer_store()
                    .read(cx)
                    .buffers()
                    .filter_map(|other| {
                        if other == buffer || !other.read(cx).is_dirty() {
                            return None;
                        }
                        let absolute = trees.absolutize(&project_path(&other, cx)?, cx)?;
                        (absolute != path).then(|| (absolute, other.read(cx).text()))
                    })
                    .collect::<Vec<_>>()
            })?;
            let source_path = path.clone();
            let result = cx
                .background_spawn(async move {
                    cpp_semantics::lookup(
                        &source_path,
                        &root,
                        &text,
                        offset,
                        declarations,
                        &overlays,
                    )
                })
                .await;
            if buffer.read_with(cx, |b, _| b.version() != *snapshot.version()) {
                return Ok(None);
            }
            let Some(target) = result else {
                return Ok(if punctuation { None } else { links });
            };
            let destination = if target.path == path {
                buffer.clone()
            } else {
                let tree_task = project.update(cx, |store, cx| {
                    store.worktree_store().update(cx, |trees, cx| {
                        trees.find_or_create_worktree(&target.path, false, cx)
                    })
                })?;
                let (tree, relative) = tree_task.await?;
                let open = project.update(cx, |store, cx| {
                    let path = ProjectPath {
                        worktree_id: tree.read(cx).id(),
                        path: relative,
                    };
                    store
                        .buffer_store()
                        .update(cx, |buffers, cx| buffers.open_buffer(path, cx))
                })?;
                open.await?
            };
            let range = destination.read_with(cx, |b, _| {
                (b.text() == target.text)
                    .then(|| b.anchor_before(target.range.start)..b.anchor_after(target.range.end))
            });
            let Some(range) = range else {
                return Ok(links);
            };
            if buffer.read_with(cx, |b, _| b.version() != *snapshot.version()) {
                return Ok(None);
            }
            Ok(Some(vec![LocationLink {
                origin: None,
                target: Location {
                    buffer: destination,
                    range,
                },
            }]))
        });
        self.guard_symbol_query(task, cx)
    }

    pub(super) fn syntax_references(
        &self,
        buffer: &Entity<Buffer>,
        offset: usize,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Vec<Location>>>> {
        if !self.symbol_source_enabled(project_path(buffer, cx).as_ref(), cx) {
            return Task::ready(Ok(None));
        }
        if self.upstream_client().is_some() {
            let point = offset.to_point_utf16(&buffer.read(cx).snapshot());
            let task = self.request_remote_syntax_symbols(
                buffer,
                offset,
                proto::get_syntax_symbols::Kind::References,
                trace.clone(),
                cx,
            );
            let buffer = buffer.clone();
            let task = cx.spawn(async move |store, cx| {
                let response = task.await?;
                let store = store.upgrade().context("Symbol query store was released")?;
                let locations = GetReferences { position: point }
                    .response_from_proto(
                        response.references.context("Missing remote references")?,
                        store,
                        buffer,
                        cx.clone(),
                    )
                    .await?;
                trace.record(
                    "remote_decoded",
                    format_args!("references={}", locations.len()),
                );
                Ok((!locations.is_empty()).then_some(locations))
            });
            return self.guard_symbol_query(task, cx);
        }
        if !self.supports_syntax_symbols(buffer, cx) {
            trace.record(
                "skipped",
                format_args!(
                    "reason=unsupported_host_buffer language={:?} local_host={}",
                    buffer.read(cx).language().map(|language| language.name()),
                    self.as_local().is_some()
                ),
            );
            return Task::ready(Ok(None));
        }
        let task = self.prepare_symbol_query(
            buffer,
            offset,
            false,
            SymbolQuerySource::Buffer,
            trace.clone(),
            cx,
        );
        let buffer = buffer.clone();
        let task = cx.spawn(async move |project, cx| {
            let Some(prepared) = task.await? else {
                return Ok(None);
            };
            let source_snapshot = prepared.source_snapshot.clone();
            let resolution_trace = trace.clone();
            let (prepared, references, archive_failed) = cx
                .background_spawn(async move {
                    if prepared.complete
                        && let Some(query) = &prepared.bellevue
                        && let Ok(caret) =
                            u32::try_from(prepared.source_snapshot.offset_to_offset_utf16(offset).0)
                        && let Some(references) = query.references(&prepared, caret)
                    {
                        return (prepared.clone(), references, false);
                    }
                    let documents = QueryFiles::new(&prepared);
                    let mut references =
                        std::collections::BTreeMap::<usize, Vec<std::ops::Range<usize>>>::new();
                    if let Some(occurrence) = documents
                        .document(prepared.source)
                        .and_then(|source| source.occurrence_at(offset))
                    {
                        resolution_trace.record(
                            "symbol",
                            format_args!(
                                "name={:?} receiver={:?}",
                                bounded_name(&occurrence.name),
                                occurrence.receiver
                            ),
                        );
                        let index = documents.index();
                        let (resolved, diagnostics) =
                            index.resolve_with_diagnostics(prepared.source, &occurrence);
                        resolution_trace.record(
                            "resolved",
                            format_args!("targets={} diagnostics={diagnostics:?}", resolved.len()),
                        );
                        if let Some(target) = resolved.first().copied().filter(|target| {
                            (prepared.complete
                                || target.document == prepared.source
                                    && documents
                                        .document(target.document)
                                        .is_some_and(|file| file.symbols[target.symbol].local))
                                && resolved
                                    .iter()
                                    .all(|other| index.same_symbol(*target, *other))
                        }) {
                            let Some(target_file) = documents.document(target.document) else {
                                return (prepared.clone(), Vec::new(), documents.failed.get());
                            };
                            let name = &target_file.symbols[target.symbol].name;
                            for document in documents.reference_files(name) {
                                let Some(file) = documents.document(document) else {
                                    continue;
                                };
                                if !prepared.complete && document != prepared.source {
                                    continue;
                                }
                                for (symbol, declaration) in file.symbols.iter().enumerate() {
                                    if index
                                        .same_symbol(target, SymbolLocation { document, symbol })
                                    {
                                        references
                                            .entry(document)
                                            .or_default()
                                            .push(declaration.range.clone());
                                    }
                                }
                                for occurrence in &file.occurrences {
                                    if occurrence.name != index.name_in_document(document, target) {
                                        continue;
                                    }
                                    let candidates = index.resolve(document, occurrence);
                                    if !candidates.is_empty()
                                        && candidates
                                            .iter()
                                            .all(|candidate| index.same_symbol(target, *candidate))
                                    {
                                        references
                                            .entry(document)
                                            .or_default()
                                            .push(occurrence.range.clone());
                                    }
                                }
                            }
                        }
                    }
                    resolution_trace.record(
                        "resolved",
                        format_args!(
                            "references={} files={}",
                            references.values().map(Vec::len).sum::<usize>(),
                            references.len()
                        ),
                    );
                    let references = references
                        .into_iter()
                        .filter_map(|(id, ranges)| {
                            let file = documents.document(id)?;
                            Some((id, ranges, file.text.clone()))
                        })
                        .collect::<Vec<_>>();
                    (prepared.clone(), references, documents.failed.get())
                })
                .await;
            if archive_failed {
                project
                    .update(cx, |store, cx| store.refresh_symbol_index(cx))
                    .ok();
                anyhow::bail!(
                    "Tree-sitter index data could not be read. The index is being repaired."
                );
            }
            if buffer.read_with(cx, |buffer, _| {
                buffer.version() != *source_snapshot.version()
            }) {
                return Ok(None);
            }
            let mut locations = Vec::new();
            for (document, ranges, indexed_text) in references {
                let file = &prepared.files[document];
                let target = if document == prepared.source {
                    buffer.clone()
                } else if let Some(path) = &file.path {
                    let task = project.update(cx, |project, cx| {
                        project
                            .buffer_store()
                            .update(cx, |buffers, cx| buffers.open_buffer(path.clone(), cx))
                    })?;
                    match task.await {
                        Ok(target) => target,
                        Err(error) => {
                            log::warn!("Opening syntax index target {path:?}: {error:#}");
                            continue;
                        }
                    }
                } else {
                    continue;
                };
                let ranges = target.read_with(cx, |buffer, _| {
                    if buffer.text() != indexed_text.as_ref() {
                        return Vec::new();
                    }
                    ranges
                        .into_iter()
                        .map(|range| {
                            buffer.anchor_before(range.start)..buffer.anchor_after(range.end)
                        })
                        .collect::<Vec<_>>()
                });
                locations.extend(ranges.into_iter().map(|range| Location {
                    buffer: target.clone(),
                    range,
                }));
            }
            if buffer.read_with(cx, |buffer, _| {
                buffer.version() != *source_snapshot.version()
            }) {
                return Ok(None);
            }
            Ok((!locations.is_empty()).then_some(locations))
        });
        self.guard_symbol_query(task, cx)
    }

    pub(super) fn syntax_completions(
        &self,
        buffer: &Entity<Buffer>,
        offset: usize,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        if !self.symbol_source_enabled(project_path(buffer, cx).as_ref(), cx) {
            return Task::ready(Ok(Vec::new()));
        }
        if self.upstream_client().is_some() {
            let position = buffer.read(cx).anchor_after(offset);
            let task = self.request_remote_syntax_symbols(
                buffer,
                offset,
                proto::get_syntax_symbols::Kind::Completions,
                trace.clone(),
                cx,
            );
            let buffer = buffer.clone();
            let task = cx.spawn(async move |store, cx| {
                let response = task.await?;
                let store = store.upgrade().context("Symbol query store was released")?;
                let core = GetCompletions {
                    position,
                    server_id: None,
                    context: lsp::CompletionContext {
                        trigger_kind: lsp::CompletionTriggerKind::INVOKED,
                        trigger_character: None,
                    },
                }
                .response_from_proto(
                    response.completions.context("Missing remote completions")?,
                    store,
                    buffer.clone(),
                    cx.clone(),
                )
                .await?;
                anyhow::ensure!(
                    response.completion_labels.len() == core.completions.len(),
                    "Remote symbol completion labels do not match candidates"
                );
                let language = buffer.read_with(cx, |buffer, _| buffer.language().cloned());
                let mut completions = crate::lsp_store::populate_labels_for_completions(
                    core.completions,
                    language,
                    None,
                )
                .await;
                for (completion, label) in completions.iter_mut().zip(response.completion_labels) {
                    completion.label = CodeLabel::plain(label, Some(&completion.new_text));
                    completion.match_start = Some(completion.replace_range.start);
                }
                trace.record(
                    "remote_decoded",
                    format_args!("completions={}", completions.len()),
                );
                if completions.is_empty() {
                    return Ok(Vec::new());
                }
                Ok(vec![CompletionResponse {
                    completions,
                    is_incomplete: core.is_incomplete,
                    display_options: Default::default(),
                }])
            });
            return self.guard_symbol_query(task, cx);
        }
        if !self.supports_syntax_symbols(buffer, cx) {
            trace.record(
                "skipped",
                format_args!(
                    "reason=unsupported_host_buffer language={:?} local_host={}",
                    buffer.read(cx).language().map(|language| language.name()),
                    self.as_local().is_some()
                ),
            );
            return Task::ready(Ok(Vec::new()));
        }
        let task = self.prepare_symbol_query(
            buffer,
            offset,
            true,
            SymbolQuerySource::Buffer,
            trace.clone(),
            cx,
        );
        let buffer = buffer.clone();
        let task = cx.spawn(async move |project, cx| {
            let Some(prepared) = task.await? else {
                return Ok(Vec::new());
            };
            let source_snapshot = prepared.source_snapshot.clone();
            let resolution_trace = trace.clone();
            let (completions, archive_failed) = cx
                .background_spawn(async move {
                    if prepared.complete
                        && let Some(query) = &prepared.bellevue
                        && let Ok(caret) =
                            u32::try_from(prepared.source_snapshot.offset_to_offset_utf16(offset).0)
                    {
                        let items = query.completions(&prepared.source_snapshot, caret);
                        if !items.is_empty() {
                            return (items, false);
                        }
                    }
                    let documents = QueryFiles::new(&prepared);
                    let Some((range, occurrence)) = documents
                        .document(prepared.source)
                        .and_then(|source| source.completion_context(offset))
                    else {
                        return (Vec::new(), documents.failed.get());
                    };
                    let replace_range = prepared.source_snapshot.anchor_before(range.start)
                        ..prepared.source_snapshot.anchor_after(range.end);
                    resolution_trace.record(
                        "completion_context",
                        format_args!(
                            "prefix={:?} receiver={:?}",
                            bounded_name(&occurrence.name),
                            occurrence.receiver
                        ),
                    );
                    let index = documents.index();
                    let completions = index
                        .complete(prepared.source, &occurrence)
                        .into_iter()
                        .filter_map(|location| {
                            let symbol = documents
                                .document(location.document)?
                                .symbols
                                .get(location.symbol)?;
                            let name = index.name_in_document(prepared.source, location).to_owned();
                            let label = if let Some(signature) = &symbol.signature {
                                format!("{name}({signature}){}", symbol.method_qualifiers)
                            } else {
                                name.clone()
                            };
                            let label = if symbol.type_name.is_empty() {
                                label
                            } else {
                                format!("{label}  {}", symbol.type_name)
                            };
                            Some(syntax_completion(
                                replace_range.clone(),
                                name,
                                label,
                                symbol.kind.completion_kind(),
                            ))
                        })
                        .collect::<Vec<_>>();
                    (completions, documents.failed.get())
                })
                .await;
            if archive_failed {
                project
                    .update(cx, |store, cx| store.refresh_symbol_index(cx))
                    .ok();
                anyhow::bail!(
                    "Tree-sitter index data could not be read. The index is being repaired."
                );
            }
            if buffer.read_with(cx, |buffer, _| {
                buffer.version() != *source_snapshot.version()
            }) || completions.is_empty()
            {
                return Ok(Vec::new());
            }
            Ok(vec![CompletionResponse {
                completions,
                display_options: Default::default(),
                is_incomplete: true,
            }])
        });
        self.guard_symbol_query(task, cx)
    }
}

fn syntax_completion(
    replace_range: Range<text::Anchor>,
    name: String,
    label: String,
    kind: lsp::CompletionItemKind,
) -> Completion {
    Completion {
        match_start: Some(replace_range.start),
        replace_range,
        label: CodeLabel::plain(label, Some(&name)),
        new_text: name,
        source: CompletionSource::SyntaxSymbol { kind },
        documentation: None,
        icon_path: None,
        icon_color: None,
        snippet_deduplication_key: None,
        insert_text_mode: None,
        confirm: None,
        group: None,
    }
}

fn send_remote_symbol_query(
    client: AnyProtoClient,
    request: proto::GetSyntaxSymbols,
    trace: SymbolQueryTrace,
    cx: &App,
) -> Task<Result<proto::GetSyntaxSymbolsResponse>> {
    let mut cancellation = RemoteQueryCancellation {
        client: client.clone(),
        request: Some(proto::CancelSyntaxSymbols {
            project_id: request.project_id,
            trace_id: request.trace_id.clone(),
        }),
    };
    let project_id = request.project_id;
    cx.background_executor().spawn(async move {
        trace.record("remote_send", format_args!("project_id={project_id}"));
        let response = client
            .request(request)
            .await
            .context("Remote symbol index request failed")?;
        cancellation.disarm();
        trace.record(
            "remote_received",
            format_args!(
                "definitions={} declarations={} references={} completions={}",
                response
                    .definitions
                    .as_ref()
                    .map_or(0, |value| value.links.len()),
                response
                    .declarations
                    .as_ref()
                    .map_or(0, |value| value.links.len()),
                response
                    .references
                    .as_ref()
                    .map_or(0, |value| value.locations.len()),
                response
                    .completions
                    .as_ref()
                    .map_or(0, |value| value.completions.len())
            ),
        );
        Ok(response)
    })
}
fn project_path(buffer: &Entity<Buffer>, cx: &App) -> Option<ProjectPath> {
    let file = buffer.read(cx).file()?;
    Some(ProjectPath {
        worktree_id: file.worktree_id(cx),
        path: file.path().clone(),
    })
}

fn buffer_index(
    cache: &Mutex<DocumentCache>,
    path: Option<&ProjectPath>,
    snapshot: &BufferSnapshot,
    language: &Arc<Language>,
) -> Result<DiskDocument> {
    if let Some(kind) = SymbolLanguage::for_name(language.name().as_ref())
        && bellevue::grammar(kind).is_some()
    {
        return Ok(DiskDocument::source(
            kind,
            language,
            DeferredSource::Buffer(snapshot.as_rope().clone()),
        ));
    }
    cached_buffer_document(cache, path, snapshot, language).map(DiskDocument::Memory)
}

fn cached_buffer_document(
    cache: &Mutex<DocumentCache>,
    path: Option<&ProjectPath>,
    snapshot: &BufferSnapshot,
    language: &Arc<Language>,
) -> Result<Arc<Document>> {
    let stamp = format!(
        "buffer:{:?}:{:?}:{:?}",
        snapshot.remote_id(),
        snapshot.version(),
        language.id(),
    );
    if let Some(document) = path.and_then(|path| cache.lock().get(path, &stamp)) {
        return Ok(document);
    }
    let document = index_snapshot(snapshot, language, path)?;
    if let Some(path) = path {
        cache.lock().insert(path.clone(), stamp, document.clone());
    }
    Ok(document)
}

async fn build_disk_index(
    fs: &dyn fs::Fs,
    languages: &Arc<LanguageRegistry>,
    settings: &DiskLanguageSettings,
    worktrees: &[(worktree::Snapshot, PathBuf)],
    previous: Option<&DiskIndex>,
    generation: DiskGeneration,
    trace: Option<&SymbolQueryTrace>,
    progress: &mut IndexProgress,
    obsolete: &AtomicBool,
    changed: &HashSet<ProjectPath>,
    refresh: &HashMap<worktree::WorktreeId, bool>,
) -> Option<DiskIndex> {
    let mut supported = HashMap::default();
    let mut failed_grammars = HashSet::default();
    for kind in SymbolLanguage::ALL {
        let name = kind.name();
        if languages.available_language_for_name(name).is_none() {
            continue;
        }
        match languages.language_for_name(name).await {
            Ok(language) if language.grammar().is_some() => {
                supported.insert(language.id(), language);
            }
            Ok(_) => {}
            Err(error) => {
                failed_grammars.insert(kind);
                log::warn!("Loading {name} grammar for syntax index: {error:#}");
                progress.log(format!("Could not load {name} grammar: {error:#}"));
            }
        }
    }

    let native_languages = supported
        .values()
        .filter_map(|language| {
            let kind = SymbolLanguage::for_name(language.name().as_ref())?;
            bellevue::grammar(kind).map(|_| (kind, language.clone()))
        })
        .collect();
    let mut grammar_versions = supported
        .values()
        .map(|language| {
            let name = language.name();
            let file = languages.grammar_file_for_language(name.as_ref());
            let stamp = file
                .as_ref()
                .and_then(|path| std::fs::metadata(path).ok())
                .and_then(|metadata| Some((metadata.len(), metadata.modified().ok()?)));
            let outline = language
                .grammar()
                .and_then(|grammar| grammar.outline_config.as_ref())
                .map(|outline| outline.source_hash);
            format!(
                "{name:?}:{file:?}:{stamp:?}:{outline:?}:{:?}",
                language.config().matcher
            )
        })
        .collect::<Vec<_>>();
    grammar_versions.sort();
    let grammar_versions = grammar_versions.join(";");
    let previous_bellevue = previous.and_then(|disk| disk.bellevue.as_ref());
    let previous = previous.filter(|previous| {
        previous.generation.settings == generation.settings
            && previous.generation.languages == generation.languages
    });
    let reusable = previous.filter(|previous| previous.failed_grammars == failed_grammars);
    let mut entries = HashMap::default();
    let mut archives = HashMap::default();
    let mut retry_needed = false;
    let mut failed_files = HashMap::default();
    let total = worktrees
        .iter()
        .map(|(tree, _)| tree.visible_file_count() as u64)
        .sum();
    let mut scanned = 0u64;
    let mut reads = 0;
    progress.start_files(total).await;
    for (worktree, full_root) in worktrees {
        let root = worktree.root_name_str();
        // A manual refresh only rescans its requested roots. Preserve the other
        // roots' published documents unless filesystem events also affected them.
        if !refresh.is_empty()
            && !refresh.contains_key(&worktree.id())
            && !changed.iter().any(|path| path.worktree_id == worktree.id())
            && let Some(index) = reusable.filter(|index| index.retry_after.is_none())
            && index
                .archives
                .get(&worktree.id())
                .is_none_or(|(archive, _)| !archive.needs_repair())
        {
            entries.extend(
                index
                    .entries
                    .iter()
                    .filter(|(path, _)| path.worktree_id == worktree.id())
                    .map(|(path, entry)| (path.clone(), entry.clone())),
            );
            if let Some(archive) = index.archives.get(&worktree.id()) {
                archives.insert(worktree.id(), archive.clone());
            }
            scanned += worktree.visible_file_count() as u64;
            continue;
        }
        let absolute_root: &std::path::Path = worktree.abs_path().as_ref();
        let relative_error = |error: &anyhow::Error| {
            format!("{error:#}").replace(absolute_root.to_string_lossy().as_ref(), root)
        };
        let mut counts = IndexCounts::default();
        progress.start_worktree(root).await;
        if obsolete.load(Ordering::Relaxed) {
            return None;
        }

        let archive = if !fs.is_fake() && worktree.root_entry().is_some_and(|entry| entry.is_dir())
        {
            match ArchiveDirectory::open(absolute_root) {
                Ok(archive) => Some(Arc::new(archive)),
                Err(error) => {
                    log::warn!("Opening Tree-sitter symbol archive: {error:#}");
                    progress.log(format!(
                        "Could not open index cache for {root}: {}",
                        relative_error(&error)
                    ));
                    None
                }
            }
        } else {
            None
        };
        let archive = if let Some(archive) = archive {
            match archive.lock() {
                Ok(guard) => {
                    if obsolete.load(Ordering::Relaxed) {
                        return None;
                    }
                    if let Some((old, _)) =
                        previous.and_then(|index| index.archives.get(&worktree.id()))
                    {
                        archive.copy_repairs(old);
                    }
                    let manifest = match archive.manifest() {
                        Ok(manifest) => Some(manifest),
                        Err(error) => {
                            log::debug!("Reading Tree-sitter symbol archive: {error:#}");
                            progress.log(format!(
                                "Could not reuse index cache for {root}: {}",
                                relative_error(&error)
                            ));
                            None
                        }
                    };
                    match archive.reuse_or_collect(manifest.as_ref()) {
                        Ok(()) => Some((archive, guard, manifest)),
                        Err(error) => {
                            log::warn!("Preparing Tree-sitter symbol archive: {error:#}");
                            progress.log(format!(
                                "Could not prepare index cache for {root}: {}",
                                relative_error(&error)
                            ));
                            None
                        }
                    }
                }
                Err(error) => {
                    log::warn!("Locking Tree-sitter symbol archive: {error:#}");
                    progress.log(format!(
                        "Could not lock index cache for {root}: {}",
                        relative_error(&error)
                    ));
                    None
                }
            }
        } else {
            None
        };
        let archive_key = format!("{}:{grammar_versions}", settings.archive_key(worktree.id()));
        let manual = refresh.get(&worktree.id()).copied();
        let reusable = reusable.filter(|_| manual != Some(true));
        let old_manifest = archive
            .as_ref()
            .and_then(|(_, _, manifest)| manifest.as_ref())
            .filter(|_| manual != Some(true))
            .filter(|manifest| manifest.settings == archive_key && failed_grammars.is_empty());
        let storage = archive.as_ref().map(|(archive, _, _)| archive);
        let mut manifest = Manifest::new(archive_key);
        for entry in worktree.files(false, 0) {
            if obsolete.load(Ordering::Relaxed) {
                return None;
            }
            scanned += 1;
            if scanned.is_multiple_of(64) {
                progress.periodic(scanned - 1, root, None).await;
                smol::future::yield_now().await;
            }
            if entry.is_external || entry.is_private || entry.is_fifo {
                counts.skipped += 1;
                continue;
            }

            let path = ProjectPath {
                worktree_id: worktree.id(),
                path: entry.path.clone(),
            };
            let relative = path.path.as_unix_str();
            let stamp = FileStamp::new(entry);
            let archived = old_manifest
                .as_ref()
                .and_then(|manifest| manifest.files.get(relative))
                .filter(|record| Some(&record.stamp) == stamp.as_ref())
                .filter(|record| {
                    record.document.as_ref().is_none_or(|record| {
                        storage.is_some_and(|archive| archive.contains_document(record))
                    })
                });
            let cached = reusable
                .and_then(|index| index.entries.get(&path))
                .filter(|cached| cached.matches(entry) && storage.is_none());
            // A rescan can report a write that preserved the inode, size and mtime.
            let may_reuse = if (manual == Some(false) || changed.contains(&path))
                && (archived.is_some() || cached.is_some())
            {
                let document = archived.and_then(|r| r.document.as_ref());
                let memory = cached.and_then(|e| e.document.as_ref());
                if document.is_none() && memory.is_none() {
                    false
                } else if let Ok(bytes) = fs.load_bytes(&worktree.absolutize(&path.path)).await
                    && let Ok(mut decoded) = file_content::decode_text(bytes)
                {
                    language::LineEnding::normalize(&mut decoded.text);
                    let digest: [u8; 32] = Sha256::digest(decoded.text.as_bytes()).into();
                    document.is_some_and(|r| r.text_digest == digest)
                        || memory.is_some_and(|doc| doc.digest() == digest)
                } else {
                    false
                }
            } else {
                true
            };
            let archived = archived.filter(|_| may_reuse);
            let cached = cached.filter(|_| may_reuse);
            let document = if let (Some(archive), Some(record)) = (storage, archived) {
                manifest.files.insert(relative.to_owned(), record.clone());
                if record.document.is_some() {
                    counts.disk += 1;
                } else {
                    counts.skipped += 1;
                }
                record
                    .document
                    .as_ref()
                    .map(|record| DiskDocument::archived(archive, record, &native_languages))
            } else if let Some(cached) = cached {
                if cached.document.is_some() {
                    counts.memory += 1;
                } else {
                    counts.skipped += 1;
                }
                cached.document.clone()
            } else {
                progress.periodic(scanned - 1, root, Some(relative)).await;
                reads += 1;
                match read_disk_document(
                    fs, languages, &supported, settings, &path, worktree, full_root,
                )
                .await
                {
                    Ok(document) => {
                        let indexed = document.is_some();
                        let document = if let (Some(archive), Some(stamp)) = (storage, stamp) {
                            let absolute_path = worktree.absolutize(&path.path);
                            let current_stamp = fs
                                .metadata(&absolute_path)
                                .await
                                .log_err()
                                .flatten()
                                .and_then(|metadata| {
                                    FileStamp::from_metadata(
                                        metadata.mtime,
                                        metadata.len,
                                        metadata.inode,
                                    )
                                });
                            if current_stamp.as_ref() != Some(&stamp) {
                                retry_needed = true;
                                counts.failed += 1;
                                progress.log(format!(
                                    "Failed {}: file changed during indexing",
                                    display_file(root, relative)
                                ));
                                if let Some(document) = document {
                                    failed_files.insert(path, document.language());
                                }
                                continue;
                            }

                            let record = match document.as_ref() {
                                Some(DiskDocument::Source(source)) => source
                                    .text()
                                    .and_then(|text| archive.store_source(source.kind, &text))
                                    .map(Some),
                                Some(document) => document
                                    .load(&path)
                                    .and_then(|doc| archive.store_document(&doc))
                                    .map(Some),
                                None => Ok(None),
                            };
                            match record {
                                Ok(record) => {
                                    manifest.files.insert(
                                        relative.to_owned(),
                                        FileRecord {
                                            stamp,
                                            document: record.clone(),
                                        },
                                    );
                                    record.map(|record| {
                                        DiskDocument::archived(archive, &record, &native_languages)
                                    })
                                }
                                Err(error) => {
                                    log::warn!("Writing symbol index for {path:?}: {error:#}");
                                    progress.log(format!(
                                        "Could not save index for {}; using memory: {}",
                                        display_file(root, relative),
                                        relative_error(&error)
                                    ));
                                    retry_needed = true;
                                    document
                                }
                            }
                        } else {
                            document
                        };
                        if indexed {
                            counts.indexed += 1;
                            progress.log(format!("Indexed {}", display_file(root, relative)));
                        } else {
                            counts.skipped += 1;
                        }
                        document
                    }
                    Err(error) => {
                        log::warn!("Indexing {path:?}: {error:#}");
                        counts.failed += 1;
                        progress.log(format!(
                            "Failed {root}/{relative}: {}",
                            relative_error(&error)
                        ));
                        retry_needed = true;
                        let (full_path, absolute_path) = disk_paths(&path, worktree, full_root);
                        let language = previous
                            .and_then(|index| index.entries.get(&path))
                            .and_then(|entry| entry.document.as_ref())
                            .map(DiskDocument::language)
                            .or_else(|| previous?.failed_files.get(&path).copied())
                            .or_else(|| {
                                let id = settings.path_language(
                                    languages,
                                    &path,
                                    &full_path,
                                    &absolute_path,
                                    worktree.path_style(),
                                    None,
                                )?;
                                SymbolLanguage::for_name(supported.get(&id)?.name().as_ref())
                            });
                        if let Some(language) = language {
                            failed_files.insert(path, language);
                        }
                        continue;
                    }
                }
            };
            entries.insert(
                path,
                DiskIndexEntry {
                    modified: entry.mtime,
                    size: entry.size,
                    inode: entry.inode,
                    document,
                },
            );
        }
        if manual == Some(true) && counts.failed != 0 {
            progress
                .phase(format!(
                    "Full refresh failed for {root}; keeping its previous index"
                ))
                .await;
            return None;
        }
        if let Some((archive, _guard, _)) = &archive {
            if obsolete.load(Ordering::Relaxed) {
                return None;
            }
            match archive.store_manifest(manifest, old_manifest) {
                Ok(mut manifest) => {
                    manifest.files.clear();
                    archives.insert(worktree.id(), (archive.clone(), manifest));
                }
                Err(error) => {
                    log::warn!("Saving Tree-sitter symbol archive: {error:#}");
                    progress.log(format!(
                        "Could not save index for {root}: {}",
                        relative_error(&error)
                    ));
                    retry_needed = true;
                }
            }
        }
        progress.finish_worktree(scanned, root, counts).await;
    }
    log::debug!(
        "Tree-sitter index ready: scanned={scanned} reads={reads} retained={}",
        entries.len()
    );
    if let Some(trace) = trace {
        trace.record(
            "disk_index_ready",
            format_args!("scanned={scanned} reads={reads} retained={}", entries.len()),
        );
    }
    let bellevue = match bellevue::Generation::reconcile(
        worktrees,
        &entries,
        previous_bellevue,
        fs.is_fake(),
        obsolete,
    ) {
        Ok(generation) => generation,
        Err(error) => {
            log::warn!("Preparing BVSS symbol index: {error:#}");
            retry_needed = true;
            None
        }
    };
    Some(DiskIndex {
        bellevue,
        generation,
        entries,
        archives,
        retry_after: retry_needed.then(|| Instant::now() + DISK_RETRY_DELAY),
        failed_files,
        failed_grammars,
        #[cfg(test)]
        source_reads: reads,
        #[cfg(test)]
        build_thread: std::thread::current().id(),
    })
}

fn disk_paths(
    path: &ProjectPath,
    worktree: &worktree::Snapshot,
    full_root: &std::path::Path,
) -> (PathBuf, PathBuf) {
    let absolute_path = worktree.absolutize(&path.path);
    let full_path = if path.path.is_empty() {
        full_root.to_path_buf()
    } else {
        full_root.join(path.path.display(worktree.path_style()).as_ref())
    };
    (full_path, absolute_path)
}

async fn read_disk_document(
    fs: &dyn fs::Fs,
    languages: &Arc<LanguageRegistry>,
    supported: &HashMap<language::LanguageId, Arc<Language>>,
    settings: &DiskLanguageSettings,
    path: &ProjectPath,
    worktree: &worktree::Snapshot,
    full_root: &std::path::Path,
) -> Result<Option<DiskDocument>> {
    let path_style = worktree.path_style();
    let (full_path, absolute_path) = disk_paths(path, worktree, full_root);
    let mut file = fs.open_sync(&absolute_path).await?;
    let (mut bytes, eof) = file_content::read_byte_header(&mut *file)?;
    let (bom, content_kind) = file_content::decode_byte_header(&bytes);
    if content_kind == file_content::ByteContent::Binary {
        return Ok(None);
    }

    // ASCII first-line matching can rule out most text resources. Files with
    // potentially different decoding or a modeline still need full detection.
    if bom.is_none()
        && content_kind == file_content::ByteContent::Unknown
        && bytes.is_ascii()
        && !bytes.contains(&0x1b)
    {
        let mut header = String::from_utf8_lossy(&bytes).into_owned();
        language::LineEnding::normalize(&mut header);
        let header = text::Rope::from(header.as_str());
        let candidate = settings
            .path_language(
                languages,
                path,
                &full_path,
                &absolute_path,
                path_style,
                Some(&header),
            )
            .is_some_and(|id| supported.contains_key(&id));
        if !candidate {
            use language::modeline::{MAX_MODELINE_BYTES, may_have_modeline};

            let mut possible_modeline = settings.modeline_lines > 0 && may_have_modeline(&bytes);
            if settings.modeline_lines > 0 && !possible_modeline && !eof {
                // The normalized prefix may be shorter than the raw bytes with CRLF.
                const PREFIX_BYTES: usize = 2 * MAX_MODELINE_BYTES;
                let additional = PREFIX_BYTES.saturating_sub(bytes.len()) as u64;
                (&mut file).take(additional).read_to_end(&mut bytes)?;
                possible_modeline = bytes.contains(&0x1b) || may_have_modeline(&bytes);

                if !possible_modeline && bytes.len() >= PREFIX_BYTES {
                    // Allow room for multibyte encodings and normalized line endings.
                    const TAIL_BYTES: u64 = 4 * MAX_MODELINE_BYTES as u64;
                    let length = file.seek(SeekFrom::End(0))?;
                    file.seek(SeekFrom::Start(length.saturating_sub(TAIL_BYTES)))?;
                    let mut tail = Vec::new();
                    (&mut file).take(TAIL_BYTES).read_to_end(&mut tail)?;
                    possible_modeline = tail.contains(&0x1b) || may_have_modeline(&tail);
                    if possible_modeline {
                        file.seek(SeekFrom::Start(bytes.len() as u64))?;
                    }
                }
            }
            if !possible_modeline {
                return Ok(None);
            }
        }
    }

    if !eof {
        file.read_to_end(&mut bytes)?;
    }
    let mut text = file_content::decode_text(bytes)?.text;
    language::LineEnding::normalize(&mut text);
    let content = text::Rope::from(text.as_str());
    let language = settings
        .language(
            languages,
            path,
            &full_path,
            &absolute_path,
            path_style,
            &content,
        )
        .and_then(|id| supported.get(&id));
    language
        .map(|language| {
            let kind = SymbolLanguage::for_name(language.name().as_ref())
                .context("Unsupported symbol language")?;
            if bellevue::grammar(kind).is_some() {
                Ok(DiskDocument::source(
                    kind,
                    language,
                    DeferredSource::Text(text.into()),
                ))
            } else {
                index_text(&text, language, Some(path)).map(DiskDocument::Memory)
            }
        })
        .transpose()
}

fn index_snapshot(
    snapshot: &BufferSnapshot,
    language: &Arc<Language>,
    path: Option<&ProjectPath>,
) -> Result<Arc<Document>> {
    if snapshot
        .language()
        .is_some_and(|current| current.id() == language.id())
        && let Some(mut document) = snapshot.symbol_index()
    {
        document.path = index_path(path);
        return Ok(Arc::new(document));
    }
    index_text(&snapshot.text(), language, path)
}

fn cpp_semantic_language(kind: SymbolLanguage, extension: Option<&str>) -> bool {
    kind == SymbolLanguage::Cpp
        || kind == SymbolLanguage::ObjectiveC && matches!(extension, Some("h" | "mm"))
}

fn index_text(
    text: &str,
    language: &Language,
    path: Option<&ProjectPath>,
) -> Result<Arc<Document>> {
    let language_kind = SymbolLanguage::for_name(language.name().as_ref())
        .context("Unsupported syntax symbol language")?;
    let grammar = language
        .grammar()
        .context("No grammar for syntax symbols")?;
    let tree = language::HighlightSource::parse(text, grammar)?;
    let mut document =
        Document::extract_with_grammar(language_kind, Arc::from(text), tree.root_node(), grammar);
    document.path = index_path(path);
    Ok(Arc::new(document))
}

fn index_path(path: Option<&ProjectPath>) -> Option<String> {
    path.map(|path| format!("{:?}/{}", path.worktree_id, path.path.as_unix_str()))
}

fn bounded_name(name: &str) -> String {
    name.chars().take(128).collect()
}

#[cfg(test)]
mod tests;
