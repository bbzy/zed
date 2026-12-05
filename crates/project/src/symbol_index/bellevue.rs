use super::{DiskDocument, DiskIndexEntry, FileDocument, IndexedFile, ProjectPath, QueryFiles};
use anyhow::{Context as _, Result};
use collections::HashMap;
use language::symbol_index::{IndexSource as _, SymbolLanguage};
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use text::{OffsetUtf16, Rope};

fn grammar(kind: SymbolLanguage) -> Option<&'static str> {
    match kind {
        SymbolLanguage::Cpp => Some("cpp"),
        SymbolLanguage::JavaScript => Some("javascript"),
        SymbolLanguage::TypeScript => Some("typescript"),
        SymbolLanguage::Tsx => Some("tsx"),
        _ => None,
    }
}

type Roots = HashMap<worktree::WorktreeId, PathBuf>;

fn absolute(roots: &Roots, path: &ProjectPath) -> Option<String> {
    let root = roots.get(&path.worktree_id)?;
    if path.path.is_empty() {
        return root.to_str().map(str::to_owned);
    }
    root.join(path.path.as_unix_str())
        .to_str()
        .map(str::to_owned)
}

struct Writer {
    _lease: Option<std::fs::File>,
    database: bvss::DiskIndex,
    generation: Option<Arc<()>>,
}

pub(super) struct Generation {
    writer: Arc<Mutex<Writer>>,
    generation: Arc<()>,
    roots: Roots,
}

fn open_database(path: &Path) -> Result<bvss::DiskIndex> {
    let path = path.to_str().context("Non-UTF-8 BVSS cache path")?;
    bvss::DiskIndex::open(path).map_err(|error| anyhow::anyhow!("Opening {path}: {error:?}"))
}

impl Generation {
    pub fn reconcile(
        worktrees: &[(worktree::Snapshot, PathBuf)],
        entries: &HashMap<ProjectPath, DiskIndexEntry>,
        previous: Option<&Self>,
        in_memory: bool,
        obsolete: &AtomicBool,
    ) -> Result<Option<Self>> {
        if worktrees.is_empty() {
            return Ok(None);
        }
        let roots: Roots = worktrees
            .iter()
            .map(|(tree, _)| (tree.id(), tree.abs_path().as_ref().to_owned()))
            .collect();
        let update = |database: &mut bvss::DiskIndex| -> Result<()> {
            let mut remaining: HashMap<_, _> = database
                .entries()
                .into_iter()
                .map(|entry| (entry.path, entry.revision))
                .collect();
            for (path, entry) in entries {
                if obsolete.load(Ordering::Relaxed) {
                    anyhow::bail!("BVSS index build superseded");
                }
                let Some(file) = &entry.document else {
                    continue;
                };
                let Some(grammar) = grammar(file.language()) else {
                    continue;
                };
                let Some(key) = absolute(&roots, path) else {
                    continue;
                };
                let digest = match file {
                    DiskDocument::Archived(_, record) => record.text_digest,
                    DiskDocument::Memory(document) => {
                        Sha256::digest(document.text.as_bytes()).into()
                    }
                };
                let revision = format!("{grammar}:{}", super::archive::hex(&digest));
                if remaining.remove(&key).as_ref() == Some(&revision) {
                    continue;
                }
                let document = file.load(path)?;
                database
                    .update_disk(
                        &key,
                        bvss::SourceFile {
                            revision,
                            text: document.text.to_string(),
                            grammar: grammar.into(),
                        },
                    )
                    .map_err(|error| anyhow::anyhow!("Updating {key}: {error:?}"))?;
            }
            for key in remaining.keys() {
                database
                    .remove_disk(key)
                    .map_err(|error| anyhow::anyhow!("Removing {key}: {error:?}"))?;
            }
            Ok(())
        };
        let generation = Arc::new(());
        let writer = if let Some(previous) = previous {
            let mut state = previous.writer.lock();
            state.generation = None;
            update(&mut state.database)?;
            state.generation = Some(generation.clone());
            previous.writer.clone()
        } else {
            let mut lease = None;
            let mut database = if in_memory {
                open_database(Path::new(":memory:"))?
            } else {
                let root = worktrees
                    .first()
                    .context("Missing BVSS project root")?
                    .0
                    .abs_path();
                let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
                let directory = paths::database_dir().join("bvss");
                let path = directory.join(format!("{key:x}.sqlite"));
                let cache = (|| -> Result<bvss::DiskIndex> {
                    std::fs::create_dir_all(&directory)?;
                    let lock = std::fs::File::options()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .open(path.with_extension("lock"))?;
                    lock.try_lock()?;
                    lease = Some(lock);
                    let filename = path.to_str().context("Non-UTF-8 BVSS cache path")?;
                    match bvss::DiskIndex::open(filename) {
                        Ok(index) => Ok(index),
                        Err(bvss::DiskIndexError::RebuildRequired) => {
                            let replacement = tempfile::NamedTempFile::new_in(&directory)?;
                            let mut index = open_database(replacement.path())?;
                            update(&mut index)?;
                            drop(index);
                            replacement.persist(&path)?;
                            open_database(&path)
                        }
                        Err(error) => anyhow::bail!("Opening BVSS database: {error:?}"),
                    }
                })();
                match cache {
                    Ok(database) => database,
                    Err(error) => {
                        log::warn!("BVSS disk cache unavailable ({error:#}), indexing in memory");
                        open_database(Path::new(":memory:"))?
                    }
                }
            };
            update(&mut database)?;
            Arc::new(Mutex::new(Writer {
                database,
                generation: Some(generation.clone()),
                _lease: lease,
            }))
        };
        Ok(Some(Self {
            writer,
            generation,
            roots,
        }))
    }

    pub fn overlay(&self, files: &[IndexedFile], kind: SymbolLanguage) -> Option<Query> {
        grammar(kind)?;
        let state = self.writer.lock();
        if !Arc::ptr_eq(state.generation.as_ref()?, &self.generation) {
            return None;
        }
        let mut view = state.database.view();
        drop(state);
        let mut paths: HashMap<String, usize> = HashMap::default();
        let mut source = None;
        let mut includes_all_references = true;
        for (id, file) in files.iter().enumerate() {
            let key = match &file.path {
                Some(path) => absolute(&self.roots, path)?,
                None => return None,
            };
            if let Some(&existing) = paths.get(&key)
                && (matches!(files[existing].document, FileDocument::Memory(_))
                    || matches!(file.document, FileDocument::Disk(_)))
            {
                continue;
            }
            let file_kind = match &file.document {
                FileDocument::Memory(document) => document.language,
                FileDocument::Disk(document) => document.language(),
            };
            if !file_kind.compatible_with(kind) {
                if grammar(file_kind).is_some() {
                    view.remove(&key);
                }
                continue;
            }
            let Some(grammar) = grammar(file_kind) else {
                includes_all_references = false;
                continue;
            };
            if id == 0 {
                source = Some(key.clone());
            }
            if let FileDocument::Memory(doc) = &file.document {
                let revision = format!("overlay:{:x}", Sha256::digest(doc.text.as_bytes()));
                if !view.update(&key, &revision, &doc.text, grammar) {
                    return None;
                }
            }
            paths.insert(key, id);
        }
        Some(Query {
            snapshot: view.snapshot(),
            view: Mutex::new(view),
            source: source?,
            paths,
            includes_all_references,
        })
    }
}

pub(super) struct Query {
    view: Mutex<bvss::Project>,
    snapshot: bvss::Snapshot,
    source: String,
    paths: HashMap<String, usize>,
    includes_all_references: bool,
}

impl Query {
    pub fn targets(
        &self,
        files: &QueryFiles<'_>,
        offset: u32,
        declarations: bool,
        cancel: &bvss::CancelHandle,
    ) -> Option<Vec<(usize, std::ops::Range<usize>, Arc<str>)>> {
        // Declarations in included headers take precedence over unrelated same-named headers.
        // Implementations and references can live outside that dependency closure.
        let hits = if declarations {
            let resolve = |including: &str, spelling: &str| {
                let path =
                    util::paths::normalize_path(&Path::new(including).parent()?.join(spelling));
                self.paths
                    .get_key_value(path.to_str()?)
                    .map(|(path, _)| path.clone())
            };
            let scoped = self
                .view
                .lock()
                .prepare_with(&self.source, |_| None, Some(&resolve), cancel)
                .ok()??;
            let scoped = scoped.declarations(&self.source, offset);
            if scoped.is_empty() {
                self.snapshot.declarations(&self.source, offset)
            } else {
                scoped
            }
        } else {
            self.snapshot.definitions(&self.source, offset)
        };
        let mut targets = Vec::new();
        for hit in hits {
            let id = *self.paths.get(&hit.path)?;
            let document = files.document(id)?;
            targets.push((
                id,
                range(
                    &Rope::from(document.text.as_ref()),
                    hit.position,
                    hit.length,
                )?,
                document.text.clone(),
            ));
        }
        (!targets.is_empty()).then_some(targets)
    }

    pub fn references(
        &self,
        files: &QueryFiles<'_>,
        offset: u32,
    ) -> Option<Vec<(usize, Vec<std::ops::Range<usize>>, Arc<str>)>> {
        if !self.includes_all_references {
            return None;
        }
        let mut result = std::collections::BTreeMap::new();
        for hit in self.snapshot.references(&self.source, offset, true) {
            let id = *self.paths.get(&hit.path)?;
            let doc = files.document(id)?;
            let ranges = result
                .entry(id)
                .or_insert_with(|| (Vec::new(), doc.text.clone(), Rope::from(doc.text.as_ref())));
            ranges.0.push(range(&ranges.2, hit.position, hit.length)?);
        }
        (!result.is_empty()).then(|| {
            result
                .into_iter()
                .map(|(id, (ranges, text, _))| (id, ranges, text))
                .collect()
        })
    }

    pub fn completions(
        &self,
        snapshot: &language::BufferSnapshot,
        offset: u32,
    ) -> Vec<crate::Completion> {
        self.snapshot
            .completions(&self.source, offset)
            .into_iter()
            .filter_map(|item| {
                let begin = text::OffsetUtf16(item.replace_start as usize);
                let end = text::OffsetUtf16(item.replace_end as usize);
                if begin > end || end > snapshot.offset_to_offset_utf16(snapshot.len()) {
                    return None;
                }
                let start = snapshot.anchor_before(snapshot.offset_utf16_to_offset(begin));
                let end = snapshot.anchor_after(snapshot.offset_utf16_to_offset(end));
                let kind = match item.kind.as_str() {
                    "method" => lsp::CompletionItemKind::METHOD,
                    "function" => lsp::CompletionItemKind::FUNCTION,
                    "field" => lsp::CompletionItemKind::FIELD,
                    "class" | "type" | "struct" => lsp::CompletionItemKind::CLASS,
                    "enum" => lsp::CompletionItemKind::ENUM,
                    "namespace" => lsp::CompletionItemKind::MODULE,
                    _ => lsp::CompletionItemKind::VARIABLE,
                };
                let label = if item.type_name.is_empty() {
                    item.display_label
                } else {
                    format!("{}  {}", item.display_label, item.type_name)
                };
                Some(super::syntax_completion(
                    start..end,
                    item.insert_text,
                    label,
                    kind,
                ))
            })
            .collect()
    }
}

fn range(text: &Rope, start: u32, length: u32) -> Option<std::ops::Range<usize>> {
    let end = OffsetUtf16(start.checked_add(length)? as usize);
    let start = OffsetUtf16(start as usize);
    if end > text.summary().len_utf16 {
        return None;
    }
    Some(text.offset_utf16_to_offset(start)..text.offset_utf16_to_offset(end))
}
