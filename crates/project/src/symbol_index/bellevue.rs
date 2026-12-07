use super::{DiskIndexEntry, IndexedFile, ProjectPath};
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use sum_tree::TreeMap;
use text::{OffsetUtf16, Rope};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(super) enum SymbolLanguage {
    Cpp,
    JavaScript,
    TypeScript,
    Tsx,
}

impl SymbolLanguage {
    pub const ALL: [Self; 4] = [Self::Cpp, Self::JavaScript, Self::TypeScript, Self::Tsx];

    pub fn name(self) -> &'static str {
        match self {
            Self::Cpp => "C++",
            Self::JavaScript => "JavaScript",
            Self::TypeScript => "TypeScript",
            Self::Tsx => "TSX",
        }
    }

    pub fn for_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    pub(super) fn grammar(self) -> &'static str {
        match self {
            Self::Cpp => "cpp",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
        }
    }

    pub fn compatible_with(self, other: Self) -> bool {
        (self == Self::Cpp) == (other == Self::Cpp)
    }
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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
    database: bvss::DiskIndex,
    // Keep the lock until SQLite has closed its exclusive connection.
    lease: Option<std::fs::File>,
    generation: Option<Arc<()>>,
}

pub(super) struct Generation {
    pub(super) root: Arc<Path>,
    families: [FamilyIndex; 2],
}

struct FamilyIndex {
    writer: Arc<Mutex<Writer>>,
    generation: Arc<()>,
    roots: Roots,
    owners: TreeMap<String, (ProjectPath, String)>,
    shadowed: Vec<IndexedFile>,
}

pub(super) fn cache_path(root: &Path, suffix: &str) -> PathBuf {
    let key = Sha256::digest(root.as_os_str().as_encoded_bytes());
    paths::database_dir()
        .join("bvss")
        .join(format!("{key:x}-{suffix}"))
}

fn open_database(path: &Path) -> Result<bvss::DiskIndex> {
    let path = path.to_str().context("Non-UTF-8 BVSS cache path")?;
    bvss::DiskIndex::open(path).map_err(|error| anyhow::anyhow!("Opening {path}: {error:?}"))
}

async fn disk_text(
    fs: &dyn fs::Fs,
    sources: &HashMap<(PathBuf, [u8; 32]), Arc<str>>,
    key: &str,
    entry: &DiskIndexEntry,
) -> Result<Arc<str>> {
    if let Some(text) = sources.get(&(PathBuf::from(key), entry.digest)) {
        return Ok(text.clone());
    }
    let mut text = file_content::decode_text(fs.load_bytes(Path::new(key)).await?)?.text;
    language::LineEnding::normalize(&mut text);
    anyhow::ensure!(
        Sha256::digest(text.as_bytes()).as_slice() == entry.digest,
        "File changed while indexing {key}"
    );
    Ok(text.into())
}

pub(super) struct Writers([Arc<Mutex<Writer>>; 2]);

impl Writers {
    pub fn open(root: &Path, in_memory: bool, previous: Option<&Generation>) -> Result<Self> {
        if let Some(previous) = previous {
            return Ok(Self(
                previous
                    .families
                    .each_ref()
                    .map(|index| index.writer.clone()),
            ));
        }
        let open = |cpp: bool| -> Result<Arc<Mutex<Writer>>> {
            let mut lease = None;
            let database = if in_memory {
                open_database(Path::new(":memory:"))?
            } else {
                let path = cache_path(root, if cpp { "cpp.sqlite" } else { "js.sqlite" });
                let cache = (|| -> Result<bvss::DiskIndex> {
                    let directory = path.parent().context("Missing BVSS cache directory")?;
                    std::fs::create_dir_all(directory)?;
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
                            let replacement = tempfile::NamedTempFile::new_in(directory)?;
                            drop(open_database(replacement.path())?);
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
                        lease = None;
                        open_database(Path::new(":memory:"))?
                    }
                }
            };
            Ok(Arc::new(Mutex::new(Writer {
                database,
                generation: None,
                lease,
            })))
        };
        Ok(Self([open(true)?, open(false)?]))
    }

    pub fn persisted(&self) -> bool {
        self.0.iter().all(|writer| writer.lock().lease.is_some())
    }

    pub fn revisions(&self) -> [HashMap<String, String>; 2] {
        self.0.each_ref().map(|writer| {
            writer
                .lock()
                .database
                .entries()
                .into_iter()
                .map(|entry| (entry.path, entry.revision))
                .collect()
        })
    }
}

impl Generation {
    pub async fn reconcile(
        writers: &Writers,
        worktrees: &[super::SymbolRoot],
        entries: &TreeMap<ProjectPath, DiskIndexEntry>,
        previous: Option<&Self>,
        touched: Option<&HashSet<ProjectPath>>,
        sources: &HashMap<(PathBuf, [u8; 32]), Arc<str>>,
        fs: &dyn fs::Fs,
        refresh: &HashMap<worktree::WorktreeId, bool>,
        obsolete: &AtomicBool,
        mut report: impl FnMut(rpc::proto::UpdateSyntaxIndexProgress),
    ) -> Result<Option<Self>> {
        if worktrees.is_empty() {
            return Ok(None);
        }
        let roots: Roots = worktrees
            .iter()
            .map(|(tree, _, _)| (tree.id(), tree.abs_path().as_ref().to_owned()))
            .collect();
        let plan = async |cpp: bool, previous: Option<&FamilyIndex>| -> Result<_> {
            let touched = touched.filter(|_| {
                previous.is_some_and(|p| {
                    p.writer
                        .lock()
                        .generation
                        .as_ref()
                        .is_some_and(|g| Arc::ptr_eq(g, &p.generation))
                })
            });
            let mut affected_keys = HashSet::default();
            let mut prior_rows = HashMap::default();
            let mut owners = previous
                .filter(|_| touched.is_some())
                .map(|p| p.owners.clone())
                .unwrap_or_default();
            let mut shadowed = Vec::new();
            let mut ordered = Vec::new();
            if let Some(touched) = touched {
                for path in touched {
                    let Some(key) = absolute(&roots, path) else {
                        continue;
                    };
                    if !affected_keys.insert(key.clone()) {
                        continue;
                    }
                    if let Some((_, revision)) = owners.remove(&key) {
                        prior_rows.insert(key.clone(), revision);
                    }
                    for (id, root) in &roots {
                        if let Ok(rel) = Path::new(&key).strip_prefix(root)
                            && let Ok(rel) =
                                util::rel_path::RelPath::new(rel, util::paths::PathStyle::local())
                        {
                            let alias = ProjectPath {
                                worktree_id: *id,
                                path: rel.into_arc(),
                            };
                            if let Some(entry) = entries.get(&alias) {
                                ordered.push((alias, entry));
                            }
                        }
                    }
                }
                if let Some(previous) = previous {
                    shadowed.extend(
                        previous
                            .shadowed
                            .iter()
                            .filter(|file| {
                                file.path
                                    .as_ref()
                                    .and_then(|p| absolute(&roots, p))
                                    .is_some_and(|k| !affected_keys.contains(&k))
                            })
                            .cloned(),
                    );
                }
            } else {
                ordered.extend(entries.iter().map(|(path, entry)| (path.clone(), entry)));
            }
            ordered.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
            let mut rows = HashMap::default();
            for (path, entry) in ordered {
                let file = entry;
                if (file.kind == SymbolLanguage::Cpp) != cpp {
                    continue;
                }
                let Some(key) = absolute(&roots, &path) else {
                    continue;
                };
                let grammar = file.kind.grammar();
                let revision = format!("{grammar}:{}", hex(&file.digest));
                if let Some((_, _, persisted)) = rows.get(&key) {
                    if &revision != persisted {
                        shadowed.push(IndexedFile {
                            path: Some(path.clone()),
                            document: super::DiskDocument::source(
                                file.kind,
                                super::DeferredSource::Text(
                                    disk_text(fs, sources, &key, file).await?,
                                ),
                            ),
                            overlay: true,
                        });
                    }
                } else {
                    owners.insert(key.clone(), (path.clone(), revision.clone()));
                    rows.insert(key, (file, grammar, revision));
                }
            }
            let generation = Arc::new(());
            let writer = writers.0[usize::from(!cpp)].clone();
            let mut remaining: HashMap<_, _> = if touched.is_some() {
                prior_rows
            } else {
                writer
                    .lock()
                    .database
                    .entries()
                    .into_iter()
                    .map(|entry| (entry.path, entry.revision))
                    .collect()
            };
            rows.retain(|key, (_, _, revision)| {
                remaining.remove(key).as_ref() != Some(revision)
                    || owners
                        .get(key)
                        .is_some_and(|(path, _)| refresh.get(&path.worktree_id) == Some(&true))
            });
            Ok((
                FamilyIndex {
                    writer,
                    generation,
                    roots: roots.clone(),
                    owners,
                    shadowed,
                },
                rows,
                remaining,
            ))
        };
        let plans = [
            plan(true, previous.map(|p| &p.families[0])).await?,
            plan(false, previous.map(|p| &p.families[1])).await?,
        ];
        let total = plans
            .iter()
            .map(|(_, updates, removals)| (updates.len() + removals.len()) as u64)
            .sum();
        let mut processed = 0;
        let display_path = |key: &str| {
            Path::new(key)
                .strip_prefix(worktrees[0].0.abs_path())
                .unwrap_or_else(|_| Path::new(key))
                .display()
                .to_string()
        };
        for (family, rows, remaining) in &plans {
            let writer = &family.writer;
            writer.lock().generation = None;
            for (key, (file, grammar, revision)) in rows {
                if obsolete.load(Ordering::Relaxed) {
                    anyhow::bail!("BVSS index build superseded");
                }
                let path = display_path(key);
                report(super::progress::file_update(
                    "Reading", &path, processed, total,
                ));
                let text = disk_text(fs, sources, key, file)
                    .await
                    .with_context(|| format!("Reading {key}"))?;
                writer
                    .lock()
                    .database
                    .update_disk_with_observer(
                        key,
                        bvss::SourceFile {
                            revision: revision.clone(),
                            text: text.to_string(),
                            grammar: (*grammar).into(),
                        },
                        Some(&mut |stage| {
                            use bvss::DiskIndexStage::*;
                            let action = match stage {
                                PreparingSource => "Preparing source for",
                                Parsing => "Parsing",
                                ExtractingSymbols => "Extracting symbols from",
                                EncodingDocument => "Encoding index for",
                                WritingDatabase => "Writing index for",
                                _ => "Indexing",
                            };
                            report(super::progress::file_update(
                                action, &path, processed, total,
                            ));
                        }),
                    )
                    .map_err(|error| anyhow::anyhow!("Updating {key}: {error:?}"))?;
                processed += 1;
            }
            for key in remaining.keys() {
                if obsolete.load(Ordering::Relaxed) {
                    anyhow::bail!("BVSS index build superseded");
                }
                report(super::progress::file_update(
                    "Removing",
                    &display_path(key),
                    processed,
                    total,
                ));
                writer
                    .lock()
                    .database
                    .remove_disk(key)
                    .map_err(|error| anyhow::anyhow!("Removing {key}: {error:?}"))?;
                processed += 1;
            }
            writer.lock().generation = Some(family.generation.clone());
        }
        if processed > 0 {
            report(rpc::proto::UpdateSyntaxIndexProgress {
                active: true,
                processed,
                total: Some(total),
                status: Some("Finishing BVSS index".into()),
                ..Default::default()
            });
        }
        Ok(Some(Self {
            root: worktrees[0].0.abs_path().clone(),
            families: plans.map(|(family, _, _)| family),
        }))
    }

    pub fn overlay(
        &self,
        files: &[IndexedFile],
        kind: SymbolLanguage,
        excluded: &[ProjectPath],
    ) -> Option<Query> {
        self.families[usize::from(kind != SymbolLanguage::Cpp)].overlay(files, kind, excluded)
    }
}

impl FamilyIndex {
    fn overlay(
        &self,
        files: &[IndexedFile],
        kind: SymbolLanguage,
        excluded: &[ProjectPath],
    ) -> Option<Query> {
        let state = self.writer.lock();
        if !Arc::ptr_eq(state.generation.as_ref()?, &self.generation) {
            return None;
        }
        let mut view = state.database.view();
        drop(state);
        for path in excluded {
            let key = absolute(&self.roots, path)?;
            if self
                .owners
                .get(&key)
                .is_some_and(|(owner, _)| owner == path)
            {
                view.remove(&key);
            }
        }
        let mut paths: HashMap<String, ProjectPath> = HashMap::default();
        let mut source = None;
        // Nested roots can assign different grammars to one filesystem path.
        // Select one owner before mutating the view and replay ambiguous rows.
        let source_root = files.first()?.path.as_ref()?.worktree_id;
        let files: Vec<_> = files
            .iter()
            .chain(self.shadowed.iter().filter(|row| {
                row.path
                    .as_ref()
                    .is_some_and(|path| path.worktree_id == source_root)
            }))
            .collect();
        let mut owners: HashMap<String, usize> = HashMap::default();
        for (id, file) in files.iter().enumerate() {
            let key = absolute(&self.roots, file.path.as_ref()?)?;
            let rank = |id: usize| {
                (
                    id == 0,
                    files[id].overlay,
                    files[id].document.kind.compatible_with(kind),
                )
            };
            owners
                .entry(key)
                .and_modify(|owner| {
                    if rank(id) > rank(*owner) {
                        *owner = id;
                    }
                })
                .or_insert(id);
        }
        for (key, id) in owners {
            let file = &files[id];
            let file_kind = file.document.kind;
            if !file_kind.compatible_with(kind) {
                view.remove(&key);
                continue;
            }
            let grammar = file_kind.grammar();
            if id == 0 {
                source = Some(key.clone());
            }
            if file.overlay || self.shadowed.iter().any(|row| row.path == file.path) {
                let text = file.document.text();
                let revision = format!("overlay:{:x}", Sha256::digest(text.as_bytes()));
                if !view.update(&key, &revision, &text, grammar) {
                    return None;
                }
            }
            paths.insert(key, file.path.clone()?);
        }
        Some(Query {
            snapshot: view.snapshot(),
            view: Mutex::new(view),
            source: source?,
            paths,
            disk_paths: self.owners.clone(),
        })
    }
}

pub(super) struct Query {
    view: Mutex<bvss::Project>,
    snapshot: bvss::Snapshot,
    source: String,
    paths: HashMap<String, ProjectPath>,
    disk_paths: TreeMap<String, (ProjectPath, String)>,
}

impl Query {
    pub fn targets(
        &self,
        offset: u32,
        declarations: bool,
        cancel: &bvss::CancelHandle,
    ) -> Option<Vec<(ProjectPath, String, u32, u32)>> {
        // Declarations in included headers take precedence over unrelated same-named headers.
        // Implementations and references can live outside that dependency closure.
        let hits = if declarations {
            let indexed_dependency = |including: &str, spelling: &str| {
                let path =
                    util::paths::normalize_path(&Path::new(including).parent()?.join(spelling));
                let key = path.to_str()?;
                (self.paths.contains_key(key) || self.disk_paths.contains_key(&key.to_string()))
                    .then(|| key.to_owned())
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
        let targets: Vec<_> = hits
            .into_iter()
            .filter_map(|hit| {
                let path = self
                    .paths
                    .get(&hit.path)
                    .or_else(|| self.disk_paths.get(&hit.path).map(|(path, _)| path))?;
                Some((path.clone(), hit.revision, hit.position, hit.length))
            })
            .collect();
        (!targets.is_empty()).then_some(targets)
    }

    pub fn references(&self, offset: u32) -> Option<Vec<(ProjectPath, String, Vec<(u32, u32)>)>> {
        let mut result = std::collections::BTreeMap::new();
        for hit in self.snapshot.references(&self.source, offset, true) {
            let path = self
                .paths
                .get(&hit.path)
                .or_else(|| self.disk_paths.get(&hit.path).map(|(path, _)| path))?;
            result
                .entry((path.clone(), hit.revision))
                .or_insert_with(Vec::new)
                .push((hit.position, hit.length));
        }
        (!result.is_empty()).then(|| {
            result
                .into_iter()
                .map(|((path, rev), ranges)| (path, rev, ranges))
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
                let bytes = range(
                    snapshot.as_rope(),
                    item.replace_start,
                    item.replace_end.checked_sub(item.replace_start)?,
                )?;
                let start = snapshot.anchor_before(bytes.start);
                let end = snapshot.anchor_after(bytes.end);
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

pub(super) fn range(text: &Rope, start: u32, length: u32) -> Option<std::ops::Range<usize>> {
    let end = OffsetUtf16(start.checked_add(length)? as usize);
    let start = OffsetUtf16(start as usize);
    if text.clip_offset_utf16(start, text::Bias::Left) != start
        || text.clip_offset_utf16(end, text::Bias::Left) != end
    {
        return None;
    }
    Some(text.offset_utf16_to_offset(start)..text.offset_utf16_to_offset(end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol_index::{DeferredSource, DiskDocument};
    use util::rel_path::rel_path;
    use worktree::WorktreeId;

    #[test]
    fn target_ranges_require_utf16_character_boundaries() {
        let text = Rope::from("a😀b");
        assert_eq!(range(&text, 1, 2), Some(1..5));
        assert_eq!(range(&text, 2, 1), None);
        assert_eq!(range(&text, 3, 2), None);
        assert_eq!(range(&text, u32::MAX, 1), None);
    }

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
        let view = FamilyIndex {
            owners: TreeMap::default(),
            shadowed: Vec::new(),
            roots,
            generation: generation.clone(),
            writer: Arc::new(Mutex::new(Writer {
                database,
                generation: Some(generation),
                lease: None,
            })),
        };
        let files = [
            IndexedFile {
                path: Some((child, rel_path("source")).into()),
                overlay: true,
                document: DiskDocument::source(
                    SymbolLanguage::Cpp,
                    DeferredSource::Text(text.into()),
                ),
            },
            IndexedFile {
                path: Some((parent, rel_path("lib/source")).into()),
                overlay: false,
                document: DiskDocument::source(
                    SymbolLanguage::JavaScript,
                    DeferredSource::Text("function otherRoot() {}".into()),
                ),
            },
        ];
        let query = view.overlay(&files, SymbolLanguage::Cpp, &[]).unwrap();
        assert_eq!(query.snapshot.named("chosen_function").len(), 1);
        assert!(query.snapshot.named("otherRoot").is_empty());
        assert_eq!(query.paths[key], (child, rel_path("source")).into());
        let mut same = files;
        same.swap(0, 1);
        same[1].document = same[0].document.clone();
        let query = view
            .overlay(&same, SymbolLanguage::JavaScript, &[])
            .unwrap();
        let matches = query.snapshot.named("otherRoot");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].revision, "wrong-root");
    }
}
