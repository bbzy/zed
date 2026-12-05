use super::{DiskIndexEntry, IndexedFile, ProjectIndex, ProjectPath};
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use language::symbol_index::SymbolLanguage;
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
use util::ResultExt as _;

pub(super) fn grammar(kind: SymbolLanguage) -> Option<&'static str> {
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
    shadowed: HashSet<ProjectPath>,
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
        // Select a stable persisted row for each absolute path. Remember only
        // aliases whose semantic input actually differs from that row.
        let mut ordered: Vec<_> = entries.iter().collect();
        ordered.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        let mut rows = HashMap::default();
        let mut shadowed = HashSet::default();
        for (path, entry) in ordered {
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
            let revision = format!("{grammar}:{}", super::archive::hex(&file.digest()));
            if let Some((_, _, _, persisted)) = rows.get(&key) {
                if &revision != persisted {
                    shadowed.insert(path.clone());
                }
            } else {
                rows.insert(key, (path, file, grammar, revision));
            }
        }
        let update = |database: &mut bvss::DiskIndex| -> Result<()> {
            let mut remaining: HashMap<_, _> = database
                .entries()
                .into_iter()
                .map(|entry| (entry.path, entry.revision))
                .collect();
            for (key, &(path, file, grammar, ref revision)) in &rows {
                if obsolete.load(Ordering::Relaxed) {
                    anyhow::bail!("BVSS index build superseded");
                }
                if remaining.remove(key).as_ref() == Some(revision) {
                    continue;
                }
                let text = file.text(path)?;
                database
                    .update_disk(
                        key,
                        bvss::SourceFile {
                            revision: revision.clone(),
                            text: text.to_string(),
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
            shadowed,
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
        // Nested roots can assign different grammars to one filesystem path.
        // Select one owner before mutating the view and replay ambiguous rows.
        let mut owners: HashMap<String, (usize, bool)> = HashMap::default();
        for (id, file) in files.iter().enumerate() {
            let key = absolute(&self.roots, file.path.as_ref()?)?;
            let rank = |id: usize| {
                (
                    id == 0,
                    files[id].overlay,
                    files[id].document.language().compatible_with(kind),
                )
            };
            owners
                .entry(key)
                .and_modify(|(owner, collision)| {
                    *collision = true;
                    if rank(id) > rank(*owner) {
                        *owner = id;
                    }
                })
                .or_insert((id, false));
        }
        for (key, (id, collision)) in owners {
            let file = &files[id];
            let file_kind = file.document.language();
            if !file_kind.compatible_with(kind) {
                if collision || file.overlay || grammar(file_kind).is_some() {
                    view.remove(&key);
                }
                continue;
            }
            let Some(grammar) = grammar(file_kind) else {
                if collision || file.overlay {
                    view.remove(&key);
                }
                includes_all_references = false;
                continue;
            };
            if id == 0 {
                source = Some(key.clone());
            }
            if file.overlay
                || file
                    .path
                    .as_ref()
                    .is_some_and(|path| self.shadowed.contains(path))
            {
                let text = file.document.text(file.path.as_ref()).ok()?;
                let revision = format!("overlay:{:x}", Sha256::digest(text.as_bytes()));
                if !view.update(&key, &revision, &text, grammar) {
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
        files: &ProjectIndex,
        offset: u32,
        declarations: bool,
        cancel: &bvss::CancelHandle,
    ) -> Option<Vec<(usize, std::ops::Range<usize>, Arc<str>)>> {
        // Declarations in included headers take precedence over unrelated same-named headers.
        // Implementations and references can live outside that dependency closure.
        let hits = if declarations {
            let indexed_dependency = |including: &str, spelling: &str| {
                let path =
                    util::paths::normalize_path(&Path::new(including).parent()?.join(spelling));
                self.paths
                    .get_key_value(path.to_str()?)
                    .map(|(key, _)| key.clone())
            };
            let scoped = self
                .view
                .lock()
                .prepare_with(&self.source, |_| None, Some(&indexed_dependency), cancel)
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
        let mut texts = std::collections::BTreeMap::new();
        for hit in hits {
            let id = *self.paths.get(&hit.path)?;
            let (text, rope) = match texts.entry(id) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let text = files.text(id).log_err()?;
                    let rope = Rope::from(text.as_ref());
                    entry.insert((text, rope))
                }
            };
            targets.push((id, range(rope, hit.position, hit.length)?, text.clone()));
        }
        (!targets.is_empty()).then_some(targets)
    }

    pub fn references(
        &self,
        files: &ProjectIndex,
        offset: u32,
    ) -> Option<Vec<(usize, Vec<std::ops::Range<usize>>, Arc<str>)>> {
        if !self.includes_all_references {
            return None;
        }
        let mut result = std::collections::BTreeMap::new();
        for hit in self.snapshot.references(&self.source, offset, true) {
            let id = *self.paths.get(&hit.path)?;
            let ranges = match result.entry(id) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let text = files.text(id).log_err()?;
                    let rope = Rope::from(text.as_ref());
                    entry.insert((Vec::new(), text, rope))
                }
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol_index::{DeferredSource, DiskDocument, tests::cpp_language};
    use util::rel_path::rel_path;
    use worktree::WorktreeId;

    #[test]
    fn syntax_index_overlapping_roots_replay_the_selected_source() {
        let parent = WorktreeId::from_usize(1);
        let child = WorktreeId::from_usize(2);
        let roots = [
            (parent, PathBuf::from("/project")),
            (child, PathBuf::from("/project/lib")),
        ]
        .into_iter()
        .collect();
        let key = "/project/lib/source";
        let text = "void chosen_function() {}";
        let mut database = bvss::DiskIndex::open(":memory:").unwrap();
        database
            .update_disk(
                key,
                bvss::SourceFile {
                    grammar: "javascript".into(),
                    revision: "wrong-root".into(),
                    text: "function otherRoot() {}".into(),
                },
            )
            .unwrap();
        let generation = Arc::new(());
        let view = Generation {
            shadowed: [(child, rel_path("source")).into()].into_iter().collect(),
            roots,
            generation: generation.clone(),
            writer: Arc::new(Mutex::new(Writer {
                database,
                generation: Some(generation),
                _lease: None,
            })),
        };
        let language = cpp_language();
        let files = [
            IndexedFile {
                path: Some((child, rel_path("source")).into()),
                overlay: false,
                document: DiskDocument::source(
                    SymbolLanguage::Cpp,
                    &language,
                    DeferredSource::Text(text.into()),
                ),
            },
            IndexedFile {
                path: Some((parent, rel_path("lib/source")).into()),
                overlay: false,
                document: DiskDocument::source(
                    SymbolLanguage::JavaScript,
                    &language,
                    DeferredSource::Text("function otherRoot() {}".into()),
                ),
            },
        ];
        let query = view.overlay(&files, SymbolLanguage::Cpp).unwrap();
        assert_eq!(query.snapshot.named("chosen_function").len(), 1);
        assert!(query.snapshot.named("otherRoot").is_empty());
        assert_eq!(query.paths[key], 0);
        let mut same = files;
        same.swap(0, 1);
        same[1].document = same[0].document.clone();
        let query = view.overlay(&same, SymbolLanguage::JavaScript).unwrap();
        let matches = query.snapshot.named("otherRoot");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].revision, "wrong-root");
    }
}
