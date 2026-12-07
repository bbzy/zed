mod bellevue;
mod progress;
mod reopen;

use crate::{
    Completion, CompletionResponse, CompletionSource, LocationLink, LspStore, Project, ProjectPath,
};
use crate::{
    CoreCompletion, CoreCompletionResponse,
    lsp_command::{GetCompletions, GetDeclarations, GetDefinitions, GetReferences, LspCommand},
};
use anyhow::{Context as _, Result};
use bellevue::SymbolLanguage;
use client::TypedEnvelope;
use collections::{HashMap, HashSet};
use futures::{
    FutureExt as _,
    future::{AbortHandle, Abortable, BoxFuture, Shared, WeakShared},
};
use gpui::{App, AppContext as _, Context, Entity, FutureExt as _, Global, Priority, Task};
use language::{
    Buffer, BufferSnapshot, CodeLabel, Language, LanguageRegistry, Location, ToOffset,
    ToPointUtf16, language_settings::AllLanguageSettings,
};
use parking_lot::Mutex;
use progress::SyntaxIndexActivity;
use rpc::{AnyProtoClient, proto};
use settings::SettingsStore;
use sha2::{Digest as _, Sha256};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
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

const DISK_RETRY_DELAY: Duration = Duration::from_secs(1);
const REMOTE_QUERY_TIMEOUT: Duration = Duration::from_secs(10);

type SymbolRoot = (worktree::LocalSnapshot, PathBuf, worktree::WorktreeSettings);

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
    pub(super) jobs: Arc<Mutex<IndexJobs>>,
    build_lock: Arc<futures::lock::Mutex<()>>,
    disk_build: Mutex<Option<DiskBuild>>,
    remote_queries: Arc<Mutex<RemoteQueries>>,
    progress: Mutex<SyntaxIndexActivity>,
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
    changes: Vec<(ProjectPath, bool)>,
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

#[derive(Clone)]
struct IndexedFile {
    path: Option<ProjectPath>,
    document: DiskDocument,
    overlay: bool,
}

struct ProjectIndex {
    bellevue: Option<bellevue::Query>,
    source_path: Option<ProjectPath>,
    source_snapshot: BufferSnapshot,
    complete: bool,
    retry_disk: bool,
    #[cfg(test)]
    disk: Arc<DiskIndex>,
}

fn matches_revision(snapshot: &BufferSnapshot, revision: &str) -> bool {
    let Some((_, digest)) = revision.split_once(':') else {
        return false;
    };
    let mut hash = Sha256::new();
    for chunk in snapshot.as_rope().chunks_in_range(0..snapshot.len()) {
        hash.update(chunk.as_bytes());
    }
    format!("{:x}", hash.finalize()) == digest
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskGeneration {
    worktree: usize,
    settings: usize,
    languages: usize,
}

struct DiskIndex {
    manifest: Option<Arc<reopen::Manifest>>,
    warning: Option<String>,
    watches: sum_tree::TreeMap<ProjectPath, Arc<fs::fs_watcher::DirectoryWatch>>,
    bellevue: Option<bellevue::Generation>,
    generation: DiskGeneration,
    entries: sum_tree::TreeMap<ProjectPath, DiskIndexEntry>,
    retry_after: Option<Instant>,
    incomplete: bool,
    failed_files: HashMap<ProjectPath, SymbolLanguage>,
    failed_grammars: HashSet<SymbolLanguage>,
    #[cfg(test)]
    source_reads: usize,
    #[cfg(test)]
    build_thread: std::thread::ThreadId,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DiskIndexEntry {
    stamp: Option<reopen::FileStamp>,
    kind: SymbolLanguage,
    digest: [u8; 32],
}

#[derive(Clone)]
struct DiskDocument {
    kind: SymbolLanguage,
    source: Arc<DeferredSource>,
}

enum DeferredSource {
    Text(Arc<str>),
    Buffer(text::Rope),
}

impl DiskDocument {
    fn source(kind: SymbolLanguage, source: DeferredSource) -> Self {
        Self {
            kind,
            source: Arc::new(source),
        }
    }

    fn text(&self) -> Arc<str> {
        match self.source.as_ref() {
            DeferredSource::Text(text) => text.clone(),
            DeferredSource::Buffer(rope) => rope.to_string().into(),
        }
    }

    fn digest(&self) -> [u8; 32] {
        match self.source.as_ref() {
            DeferredSource::Text(text) => Sha256::digest(text.as_bytes()).into(),
            DeferredSource::Buffer(rope) => {
                let mut hash = Sha256::new();
                for chunk in rope.chunks_in_range(0..rope.len()) {
                    hash.update(chunk.as_bytes());
                }
                hash.finalize().into()
            }
        }
    }
}

impl DiskIndexEntry {
    fn matches_snapshot(&self, snapshot: &BufferSnapshot, language: SymbolLanguage) -> bool {
        if self.kind != language {
            return false;
        }
        let chunks = snapshot.as_rope().chunks_in_range(0..snapshot.len());
        let mut digest = Sha256::new();
        for chunk in chunks {
            digest.update(chunk.as_bytes());
        }
        let actual: [u8; 32] = digest.finalize().into();
        actual == self.digest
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
        let filename = path
            .path
            .file_name()
            .or_else(|| absolute_path.file_name()?.to_str());
        let matched = languages.file_language_match(
            filename,
            &[full_path, absolute_path],
            content,
            path_style,
            settings,
        )?;
        if !matched.user_configured
            && filename.is_some_and(|name| name.ends_with(".h"))
            && languages
                .language_name_for_id(matched.id)
                .is_some_and(|name| name.as_ref() == "Objective-C")
            && let Some(cpp) = languages.available_language_for_name("C++")
            && cpp
                .matcher()
                .path_suffixes
                .iter()
                .any(|suffix| suffix.as_ref() == "h")
        {
            return Some(cpp.id());
        }
        Some(matched.id)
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
        source: SymbolQuerySource,
        trace: SymbolQueryTrace,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Arc<ProjectIndex>>>> {
        let path = match source {
            SymbolQuerySource::Buffer => project_path(buffer, cx),
            SymbolQuerySource::Diff(path) => path,
        };
        if !self.symbol_source_enabled(path.as_ref(), cx) {
            return Task::ready(Ok(None));
        }
        let task = self.prepare_symbol_index(buffer, path, Some(trace), cx);
        cx.background_spawn(async move { task.await.map(Some) })
    }

    fn symbol_worktrees(&self, cx: &App) -> Vec<SymbolRoot> {
        self.worktree_store()
            .read(cx)
            .worktrees()
            .filter_map(|worktree| {
                let worktree = worktree.read(cx);
                let local = worktree.as_local()?;
                self.symbol_worktree_enabled(worktree.id(), cx).then(|| {
                    (
                        local.snapshot(),
                        worktree.full_path(RelPath::empty()),
                        local.settings(),
                    )
                })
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
                    .map(|(tree, _, _)| tree.id())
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

    pub(super) fn invalidate_symbol_paths(
        &self,
        id: worktree::WorktreeId,
        paths: impl Iterator<Item = Arc<RelPath>>,
        rescan: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.symbol_worktree_enabled(id, cx) || self.as_local().is_none() {
            return;
        }
        let mut jobs = self.symbol_index.jobs.lock();
        let start = jobs.changes.len();
        jobs.changes.extend(paths.map(|path| {
            (
                ProjectPath {
                    worktree_id: id,
                    path,
                },
                rescan,
            )
        }));
        if jobs.changes.len() == start {
            return;
        }
        jobs.generation = jobs.generation.wrapping_add(1);
        drop(jobs);
        self.refresh_symbol_index(cx);
    }

    fn prepare_symbol_index(
        &self,
        source: &Entity<Buffer>,
        source_path: Option<ProjectPath>,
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
            .map(|(worktree, _, _)| worktree.id())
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
            if let Some(ready) = job.ready.upgrade() {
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
            settings.clone(),
            worktrees.clone(),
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
                    let source_document = buffer_index(&source_snapshot, source_language)?;
                    let saved_source = source_path
                        .as_ref()
                        .and_then(|path| disk.entries.get(path))
                        .filter(|doc| doc.matches_snapshot(&source_snapshot, source_document.kind));
                    let source_kind = source_document.kind;
                    let mut files = vec![IndexedFile {
                        path: source_path.clone(),
                        document: source_document,
                        overlay: saved_source.is_none(),
                    }];
                    let mut seen = HashSet::default();
                    if let Some(path) = &source_path {
                        seen.insert(path.clone());
                    }
                    let mut excluded_headers = Vec::new();
                    let mut overlays: Vec<_> = overlays.into_iter().collect();
                    overlays.sort_by(|left, right| left.0.cmp(&right.0));
                    for (path, snapshot) in overlays {
                        if !seen.insert(path.clone()) {
                            continue;
                        }

                        let disk_document = disk.entries.get(&path);
                        // A buffer in plain-text mode can still overlay a supported disk file.
                        let kind = if path
                            .path
                            .file_name()
                            .is_some_and(|name| name.ends_with(".h"))
                            && snapshot
                                .language()
                                .is_some_and(|language| language.name().as_ref() == "Objective-C")
                        {
                            worktrees
                                .iter()
                                .find(|(tree, _, _)| tree.id() == path.worktree_id)
                                .and_then(|(tree, root, _)| {
                                    let (full, absolute) = disk_paths(&path, tree, root);
                                    settings.language(
                                        &languages,
                                        &path,
                                        &full,
                                        &absolute,
                                        tree.path_style(),
                                        snapshot.as_rope(),
                                    )
                                })
                                .and_then(|id| languages.language_name_for_id(id))
                                .and_then(|name| SymbolLanguage::for_name(name.as_ref()))
                        } else {
                            snapshot
                                .language()
                                .and_then(|language| {
                                    SymbolLanguage::for_name(language.name().as_ref())
                                })
                                .or_else(|| disk_document.map(|document| document.kind))
                        };
                        let Some(kind) = kind else {
                            if disk_document.is_some() {
                                excluded_headers.push(path);
                            }
                            continue;
                        };
                        if disk_document
                            .is_some_and(|document| document.matches_snapshot(&snapshot, kind))
                        {
                            continue;
                        }
                        let document = DiskDocument::source(
                            kind,
                            DeferredSource::Buffer(snapshot.as_rope().clone()),
                        );
                        files.push(IndexedFile {
                            path: Some(path),
                            document,
                            overlay: true,
                        });
                    }

                    if let Some(trace) = &trace {
                        trace.record("index_ready", format_args!("indexed={}", files.len()));
                    }
                    let bellevue = disk.bellevue.as_ref().and_then(|generation| {
                        generation.overlay(&files, source_kind, &excluded_headers)
                    });
                    anyhow::Ok(ProjectIndex {
                        bellevue,
                        source_path,
                        source_snapshot,
                        complete: !disk.incomplete
                            && !disk
                                .failed_files
                                .values()
                                .any(|kind| kind.compatible_with(source_kind))
                            && !disk
                                .failed_grammars
                                .iter()
                                .any(|kind| kind.compatible_with(source_kind)),
                        retry_disk: disk.retry_after.is_some() || !disk.failed_grammars.is_empty(),
                        #[cfg(test)]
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

    fn reset_symbol_index(&self, cx: &mut Context<Self>) {
        let index = &self.symbol_index;
        let refresh = index.refresh.lock().take();
        index.refresh_pending.store(false, Ordering::Relaxed);
        let build = index.disk_build.lock().take();
        drop(build);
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
        self.publish_syntax_index_progress(Default::default(), self.as_local().is_none(), cx);
        self.publish_syntax_index_progress(
            proto::UpdateSyntaxIndexProgress {
                diagnostics_only: true,
                ..Default::default()
            },
            self.as_local().is_none(),
            cx,
        );
        drop(refresh);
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
            if added_only_hidden {
                let mut jobs = self.symbol_index.jobs.lock();
                jobs.generation = jobs.generation.wrapping_add(1);
                jobs.changes.extend(
                    scope
                        .enabled_worktrees
                        .difference(&previous.enabled_worktrees)
                        .map(|id| {
                            (
                                ProjectPath {
                                    worktree_id: *id,
                                    path: RelPath::empty_arc(),
                                },
                                true,
                            )
                        }),
                );
            }
            drop(previous);
            self.symbol_index.scope.replace(scope);
            if !added_only_hidden {
                let revision = &self.symbol_index.scope_revision;
                revision.set(revision.get().wrapping_add(1));
                self.reset_symbol_index(cx);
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

    pub fn syntax_index_activity(&self) -> Option<String> {
        self.symbol_index.progress.lock().activity.clone()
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
        self.publish_syntax_index_progress(Default::default(), true, cx);
        self.publish_syntax_index_progress(
            proto::UpdateSyntaxIndexProgress {
                diagnostics_only: true,
                ..Default::default()
            },
            true,
            cx,
        );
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
        mut worktrees: Vec<SymbolRoot>,
        trace: Option<SymbolQueryTrace>,
        cx: &Context<Self>,
    ) -> Shared<DiskTask> {
        let previous = state.disk.clone();
        if let Some(disk) = previous.as_ref().filter(|disk| {
            disk.generation == generation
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

        let initial_scans = if previous.is_none() {
            self.worktree_store()
                .read(cx)
                .worktrees()
                .filter_map(|tree| {
                    let tree = tree.read(cx);
                    if tree.completed_scan_id() != 0 || !self.symbol_worktree_enabled(tree.id(), cx)
                    {
                        return None;
                    }
                    Some(tree.as_local()?.scan_complete())
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let jobs = self.symbol_index.jobs.clone();
        let build_lock = self.symbol_index.build_lock.clone();
        let use_blocking_worker = !fs.is_fake();
        let mut manual_refresh = state.manual_refresh.clone();
        let mut changes = state.changes.clone();
        let obsolete = Arc::new(AtomicBool::new(false));
        let obsolete_for_worker = obsolete.clone();
        let (abort, cancellation) = AbortHandle::new_pair();
        let (sender, receiver) = futures::channel::oneshot::channel();
        cx.spawn(async move |this, cx| {
            let scanning = || proto::UpdateSyntaxIndexProgress {
                active: true,
                status: Some("Scanning files for BVSS".into()),
                ..Default::default()
            };
            let (mut progress, mut updates) = watch::channel(scanning());
            let owner = obsolete_for_worker.clone();
            let _progress_task = cx.spawn({
                let this = this.clone();
                async move |cx| {
                    while updates.changed().await.is_ok() {
                        if owner.load(Ordering::Relaxed) {
                            break;
                        }
                        let update = updates.borrow().clone();
                        if this
                            .update(cx, |store, cx| {
                                store.publish_syntax_index_progress(update, false, cx)
                            })
                            .is_err()
                        {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    }
                }
            });
            let run = async {
                if !obsolete_for_worker.load(Ordering::Relaxed) {
                    this.update(cx, |store, cx| {
                        store.publish_syntax_index_progress(scanning(), false, cx)
                    })
                    .map_err(Arc::new)?;
                }
                if !initial_scans.is_empty() {
                    futures::future::join_all(initial_scans).await;
                    worktrees = this
                        .read_with(cx, |store, cx| store.symbol_worktrees(cx))
                        .map_err(Arc::new)?;
                }
                let mut generation = generation;
                let mut previous = previous;
                loop {
                    let consumed = changes.len();
                    let build = {
                        let fs = fs.clone();
                        let languages = languages.clone();
                        let settings = settings.clone();
                        let trace = trace.clone();
                        let obsolete = obsolete_for_worker.clone();
                        let lock = build_lock.clone();
                        let refresh = manual_refresh.clone();
                        let mut reporter = progress;
                        async move {
                            let _guard = lock.lock().await;
                            let mut changed = HashMap::default();
                            for (path, rescan) in changes {
                                *changed.entry(path).or_insert(false) |= rescan;
                            }
                            let disk = build_disk_index(
                                &fs,
                                &languages,
                                &settings,
                                &worktrees,
                                previous.as_deref(),
                                generation,
                                trace.as_ref(),
                                &obsolete,
                                &changed,
                                &refresh,
                                &mut reporter,
                            )
                            .await;
                            (disk.map(Arc::new), reporter)
                        }
                    };
                    let (disk, reporter) = cx
                        .background_executor()
                        .spawn_with_priority(Priority::Low, async move {
                            if use_blocking_worker {
                                smol::unblock(move || smol::block_on(build)).await
                            } else {
                                build.await
                            }
                        })
                        .await;
                    progress = reporter;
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
                                let status = disk.warning.clone();
                                let replaced = jobs.disk.replace(disk.clone());
                                drop(jobs);
                                store.publish_syntax_index_progress(
                                    proto::UpdateSyntaxIndexProgress {
                                        diagnostics_only: true,
                                        log_lines: status.iter().cloned().collect(),
                                        status,
                                        ..Default::default()
                                    },
                                    false,
                                    cx,
                                );
                                obsolete_for_worker.store(true, Ordering::Relaxed);
                                cx.background_spawn(async move { drop(replaced) }).detach();
                                return Ok(None);
                            }
                            generation.worktree = jobs.generation;
                            let changes = jobs.changes.clone();
                            drop(jobs);
                            let trees = store.symbol_worktrees(cx);
                            Ok(Some((trees, changes)))
                        })
                        .map_err(Arc::new)??;
                    let Some((trees, next_changes)) = next else {
                        return Ok(disk);
                    };
                    changes = next_changes;
                    worktrees = trees;
                    previous = Some(disk);
                    let _ = progress.send(scanning());
                }
            };
            let result = Abortable::new(run, cancellation)
                .await
                .unwrap_or_else(|_| Err(Arc::new(anyhow::anyhow!("Syntax index build cancelled"))));
            obsolete_for_worker.store(true, Ordering::Relaxed);
            let _ = this.update(cx, |store, cx| {
                if store
                    .symbol_index
                    .disk_build
                    .lock()
                    .as_ref()
                    .is_none_or(|build| Arc::ptr_eq(&build.obsolete, &obsolete_for_worker))
                {
                    store.publish_syntax_index_progress(Default::default(), false, cx);
                }
            });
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
        let task = self.prepare_symbol_query(buffer, source, trace.clone(), cx);
        let buffer = buffer.clone();
        let task = cx.spawn(async move |project, cx| {
            let Some(prepared) = task.await? else {
                return Ok(None);
            };
            let snapshot = prepared.source_snapshot.clone();
            let cancel = bvss::CancelHandle::new();
            let _cancel_query = util::defer({
                let cancel = cancel.clone();
                move || cancel.cancel()
            });
            let targets = cx
                .background_spawn({
                    let prepared = prepared.clone();
                    async move {
                        if !prepared.complete {
                            return None;
                        }
                        let query = prepared.bellevue.as_ref()?;
                        let caret = u32::try_from(
                            prepared.source_snapshot.offset_to_offset_utf16(offset).0,
                        )
                        .ok()?;
                        query.targets(caret, declarations, &cancel)
                    }
                })
                .await;
            let Some(targets) = targets else {
                return Ok(None);
            };
            if buffer.read_with(cx, |buffer, _| buffer.version() != *snapshot.version()) {
                trace.record(
                    "discarded",
                    format_args!("reason=source_changed_during_indexing"),
                );
                return Ok(None);
            }
            let mut links = Vec::new();
            for (path, revision, start, length) in targets {
                let target = if Some(&path) == prepared.source_path.as_ref() {
                    buffer.clone()
                } else {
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
                };
                let range = target.read_with(cx, |target, _| {
                    let snapshot = target.snapshot();
                    if !matches_revision(&snapshot, &revision) {
                        trace.record(
                            "target_filtered",
                            format_args!("file={:?} reason=target_content_changed", path),
                        );
                        return None;
                    }
                    let range = bellevue::range(snapshot.as_rope(), start, length)?;
                    Some(target.anchor_before(range.start)..target.anchor_after(range.end))
                });
                if let Some(range) = range {
                    trace.record("target", format_args!("file={:?} matched=true", path));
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
            Ok((!links.is_empty()).then_some(links))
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
        let task = self.prepare_symbol_query(buffer, SymbolQuerySource::Buffer, trace.clone(), cx);
        let buffer = buffer.clone();
        let task = cx.spawn(async move |project, cx| {
            let Some(prepared) = task.await? else {
                return Ok(None);
            };
            let source_snapshot = prepared.source_snapshot.clone();
            let references = cx
                .background_spawn({
                    let prepared = prepared.clone();
                    async move {
                        if !prepared.complete {
                            return None;
                        }
                        let query = prepared.bellevue.as_ref()?;
                        let caret = u32::try_from(
                            prepared.source_snapshot.offset_to_offset_utf16(offset).0,
                        )
                        .ok()?;
                        query.references(caret)
                    }
                })
                .await;
            let Some(references) = references else {
                return Ok(None);
            };
            if buffer.read_with(cx, |buffer, _| {
                buffer.version() != *source_snapshot.version()
            }) {
                return Ok(None);
            }
            let mut locations = Vec::new();
            for (path, revision, ranges) in references {
                let target = if Some(&path) == prepared.source_path.as_ref() {
                    buffer.clone()
                } else {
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
                };
                let ranges = target.read_with(cx, |buffer, _| {
                    let snapshot = buffer.snapshot();
                    if !matches_revision(&snapshot, &revision) {
                        return Vec::new();
                    }
                    ranges
                        .into_iter()
                        .filter_map(|(start, length)| {
                            bellevue::range(snapshot.as_rope(), start, length)
                        })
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
        let task = self.prepare_symbol_query(buffer, SymbolQuerySource::Buffer, trace.clone(), cx);
        let buffer = buffer.clone();
        let task = cx.spawn(async move |_, cx| {
            let Some(prepared) = task.await? else {
                return Ok(Vec::new());
            };
            let source_snapshot = prepared.source_snapshot.clone();
            let completions = cx
                .background_spawn({
                    let prepared = prepared.clone();
                    async move {
                        if !prepared.complete {
                            return None;
                        }
                        let query = prepared.bellevue.as_ref()?;
                        let caret = u32::try_from(
                            prepared.source_snapshot.offset_to_offset_utf16(offset).0,
                        )
                        .ok()?;
                        Some(query.completions(&prepared.source_snapshot, caret))
                    }
                })
                .await;
            let Some(completions) = completions else {
                return Ok(Vec::new());
            };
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

fn buffer_index(snapshot: &BufferSnapshot, language: &Language) -> Result<DiskDocument> {
    let kind = SymbolLanguage::for_name(language.name().as_ref())
        .context("Unsupported BVSS symbol language")?;
    Ok(DiskDocument::source(
        kind,
        DeferredSource::Buffer(snapshot.as_rope().clone()),
    ))
}

async fn build_disk_index(
    fs: &Arc<dyn fs::Fs>,
    languages: &Arc<LanguageRegistry>,
    settings: &DiskLanguageSettings,
    worktrees: &[SymbolRoot],
    previous: Option<&DiskIndex>,
    generation: DiskGeneration,
    trace: Option<&SymbolQueryTrace>,
    obsolete: &AtomicBool,
    changed: &HashMap<ProjectPath, bool>,
    refresh: &HashMap<worktree::WorktreeId, bool>,
    progress: &mut watch::Sender<proto::UpdateSyntaxIndexProgress>,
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
            }
        }
    }

    let previous_bellevue = previous
        .and_then(|disk| disk.bellevue.as_ref())
        .filter(|index| {
            worktrees
                .first()
                .is_some_and(|(tree, _, _)| tree.abs_path() == &index.root)
        });
    let reusable = previous.filter(|disk| {
        disk.generation.settings == generation.settings
            && disk.generation.languages == generation.languages
            && disk.retry_after.is_none()
            && disk.failed_grammars == failed_grammars
            && previous_bellevue.is_some()
    });
    let writers = worktrees
        .first()
        .map(|(tree, _, _)| {
            bellevue::Writers::open(tree.abs_path(), fs.is_fake(), previous_bellevue)
        })
        .transpose();
    let open_writers = writers.as_ref().ok().and_then(Option::as_ref);
    let previous_manifest = reusable
        .and_then(|disk| disk.manifest.as_ref())
        .filter(|manifest| manifest.matches_roots(worktrees));
    let manifest = previous_manifest.cloned().or_else(|| {
        open_writers.filter(|writers| cfg!(unix) && writers.persisted())?;
        reopen::Manifest::open(worktrees, settings, languages)
            .log_err()
            .map(Arc::new)
    });
    let saved = if reusable.is_none() && refresh.is_empty() {
        manifest
            .as_ref()
            .zip(open_writers)
            .and_then(|(manifest, writers)| manifest.load(worktrees, writers).log_err())
            .unwrap_or_default()
    } else {
        HashMap::default()
    };
    let mut entries = reusable
        .map(|disk| disk.entries.clone())
        .unwrap_or_default();
    let mut watches = reusable
        .map(|disk| disk.watches.clone())
        .unwrap_or_default();
    let mut incomplete = false;
    let mut failed_files = HashMap::default();
    let mut warning = failed_grammars
        .iter()
        .next()
        .map(|grammar| format!("BVSS could not load the {} grammar", grammar.name()));
    let mut retry_needed = false;
    let mut reads = 0;
    let mut cache_hits = 0;
    // Retain a bounded amount of decoded input to avoid reopening small change batches.
    let mut sources = HashMap::default();
    let mut source_bytes = 0;
    let mut touched = HashSet::default();
    for (tree, full_root, exclusions) in worktrees {
        let rollback = (refresh.get(&tree.id()) == Some(&true) && reusable.is_some())
            .then(|| (entries.clone(), watches.clone()));
        let mut root_failed = false;
        let mut missing_subtree = false;
        let mut paths: Vec<_> = if reusable.is_none() || refresh.contains_key(&tree.id()) {
            vec![RelPath::empty_arc()]
        } else {
            changed
                .keys()
                .filter(|p| p.worktree_id == tree.id())
                .map(|p| p.path.clone())
                .collect()
        };
        paths.sort();
        let mut last: Option<Arc<RelPath>> = None;
        for prefix in paths {
            if last.as_ref().is_some_and(|last| prefix.starts_with(last)) {
                continue;
            }
            last = Some(prefix.clone());
            if obsolete.load(Ordering::Relaxed) {
                return None;
            }
            let first = ProjectPath {
                worktree_id: tree.id(),
                path: prefix.clone(),
            };
            let mut directory_watches = Vec::new();
            let files = if reusable.is_some()
                && !refresh.contains_key(&tree.id())
                && changed.get(&first) == Some(&false)
                && let Some(entry) = tree.entry_for_path(&prefix).filter(|entry| entry.is_file())
            {
                if entry.is_fifo
                    || entry.is_external
                    || entry.is_private
                    || (entry.is_ignored && !entry.is_always_included)
                {
                    Vec::new()
                } else {
                    vec![prefix.clone()]
                }
            } else {
                let from_snapshot = previous.is_none()
                    && refresh.is_empty()
                    && !changed.values().any(|probe| *probe);
                match tree
                    .index_files(
                        prefix.clone(),
                        exclusions,
                        fs.as_ref(),
                        from_snapshot,
                        &mut directory_watches,
                    )
                    .await
                {
                    Ok(files) => files,
                    Err(error) => {
                        warning.get_or_insert_with(|| {
                            format!(
                                "BVSS could not read {}: {error:#}",
                                tree.absolutize(&prefix).display()
                            )
                        });
                        log::warn!("Discovering BVSS input {prefix:?}: {error:#}");
                        missing_subtree = true;
                        root_failed = true;
                        continue;
                    }
                }
            };
            let obsolete_watches: Vec<_> = watches
                .iter_from(&first)
                .take_while(|(path, _)| {
                    path.worktree_id == tree.id() && path.path.starts_with(&prefix)
                })
                .map(|(path, _)| path.clone())
                .collect();
            for watch in obsolete_watches {
                watches.remove(&watch);
            }
            for (path, watch) in directory_watches {
                watches.insert(
                    ProjectPath {
                        worktree_id: tree.id(),
                        path,
                    },
                    Arc::new(watch),
                );
            }
            let removed: Vec<_> = entries
                .iter_from(&first)
                .take_while(|(path, _)| {
                    path.worktree_id == tree.id() && path.path.starts_with(&prefix)
                })
                .map(|(path, _)| path.clone())
                .collect();
            for path in removed {
                entries.remove(&path);
                touched.insert(path);
            }
            for file in files {
                if obsolete.load(Ordering::Relaxed) {
                    return None;
                }
                let path = ProjectPath {
                    worktree_id: tree.id(),
                    path: file,
                };
                let absolute = tree.absolutize(&path.path);
                let stamp = manifest
                    .as_ref()
                    .and_then(|_| reopen::FileStamp::read(&absolute));
                if let Some(entry) = saved.get(&path)
                    && stamp.is_some()
                    && stamp == entry.stamp
                    && supported
                        .values()
                        .any(|language| language.name().as_ref() == entry.kind.name())
                {
                    touched.insert(path.clone());
                    cache_hits += 1;
                    entries.insert(path, entry.clone());
                    continue;
                }
                reads += 1;
                match read_disk_document(
                    fs.as_ref(),
                    languages,
                    &supported,
                    settings,
                    &path,
                    tree,
                    full_root,
                )
                .await
                {
                    Ok(Some(document)) => {
                        let digest = document.digest();
                        touched.insert(path.clone());
                        entries.insert(
                            path.clone(),
                            DiskIndexEntry {
                                stamp: stamp.filter(|before| {
                                    reopen::FileStamp::read(&absolute).as_ref() == Some(before)
                                }),
                                kind: document.kind,
                                digest,
                            },
                        );
                        if let DeferredSource::Text(text) = document.source.as_ref()
                            && source_bytes + text.len() <= 8 * 1024 * 1024
                        {
                            source_bytes += text.len();
                            sources.insert((tree.absolutize(&path.path), digest), text.clone());
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warning.get_or_insert_with(|| {
                            format!(
                                "BVSS could not index {}: {error:#}",
                                tree.absolutize(&path.path).display()
                            )
                        });
                        log::warn!("Reading BVSS input {path:?}: {error:#}");
                        root_failed = true;
                        let (full, absolute) = disk_paths(&path, tree, full_root);
                        let prior_kind = previous.and_then(|disk| {
                            disk.entries
                                .get(&path)
                                .map(|entry| entry.kind)
                                .or_else(|| disk.failed_files.get(&path).copied())
                        });
                        if let Some(kind) = settings
                            .path_language(
                                languages,
                                &path,
                                &full,
                                &absolute,
                                tree.path_style(),
                                None,
                            )
                            .and_then(|id| supported.get(&id))
                            .and_then(|language| SymbolLanguage::for_name(language.name().as_ref()))
                        {
                            failed_files.insert(path, kind);
                        } else if let Some(kind) = prior_kind {
                            failed_files.insert(path, kind);
                        } else {
                            missing_subtree = true;
                        }
                    }
                }
            }
        }
        if root_failed {
            retry_needed = true;
            if let Some((before, previous_watches)) = rollback {
                entries = before;
                watches = previous_watches;
                touched.retain(|path| path.worktree_id != tree.id());
                failed_files.retain(|path, _| path.worktree_id != tree.id());
            } else {
                incomplete |= missing_subtree;
            }
        }
    }
    if let Some(trace) = trace {
        trace.record("disk_index_ready", format_args!("reads={reads}"));
    }
    let synchronized = match writers {
        Ok(Some(writers)) => {
            bellevue::Generation::reconcile(
                &writers,
                worktrees,
                &entries,
                previous_bellevue,
                reusable.map(|_| &touched),
                &sources,
                fs.as_ref(),
                refresh,
                obsolete,
                |update| {
                    let _ = progress.send(update);
                },
            )
            .await
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    let bellevue = match synchronized {
        Ok(bellevue) => {
            let unchanged_manifest =
                cache_hits > 0 && cache_hits == touched.len() && cache_hits == saved.len();
            if bellevue.is_some()
                && generation.languages == languages.language_configuration_version()
                && !unchanged_manifest
                && !retry_needed
                && !obsolete.load(Ordering::Relaxed)
                && let Some(manifest) = &manifest
            {
                manifest
                    .publish(&entries, previous_manifest.map(|_| &touched))
                    .log_err();
            }
            bellevue
        }
        Err(error) => {
            warning = Some(format!("BVSS synchronization failed: {error:#}"));
            log::warn!("Preparing BVSS symbol index: {error:#}");
            retry_needed = true;
            None
        }
    };
    Some(DiskIndex {
        manifest,
        incomplete,
        warning,
        watches,
        bellevue,
        generation,
        entries,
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
            Ok(DiskDocument::source(
                kind,
                DeferredSource::Text(text.into()),
            ))
        })
        .transpose()
}

#[cfg(test)]
mod tests;
