use super::{
    DiskIndexEntry, DiskLanguageSettings, ProjectPath, SymbolLanguage, SymbolRoot, bellevue,
};
use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use language::{LanguageRegistry, language_settings::AllLanguageSettings};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use sqlez::connection::Connection;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use sum_tree::TreeMap;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FileStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileStamp {
    pub(super) fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(path).ok()?;
            if !m.is_file() || m.ino() == 0 || m.ctime_nsec() == 0 {
                return None;
            }
            Some(Self {
                device: m.dev(),
                inode: m.ino(),
                size: m.size(),
                modified: (m.mtime(), m.mtime_nsec()),
                changed: (m.ctime(), m.ctime_nsec()),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            None
        }
    }
}

pub(super) struct Manifest {
    db: Mutex<Connection>,
    signature: Vec<u8>,
    roots: HashMap<worktree::WorktreeId, (usize, Arc<Path>, PathBuf)>,
}

fn file_types(settings: &AllLanguageSettings) -> BTreeMap<&str, &Vec<String>> {
    settings
        .file_types
        .iter()
        .map(|(name, (_, patterns))| (name.as_ref(), patterns))
        .collect()
}

impl Manifest {
    pub(super) fn open(
        worktrees: &[SymbolRoot],
        settings: &DiskLanguageSettings,
        languages: &LanguageRegistry,
    ) -> Result<Self> {
        let root = worktrees.first().context("missing BVSS root")?.0.abs_path();
        let path = bellevue::cache_path(root, "files.sqlite");
        let db = match Self::open_db(&path) {
            Ok(db) => db,
            Err(_) => {
                let replacement = tempfile::NamedTempFile::new_in(
                    path.parent().context("missing manifest directory")?,
                )?;
                drop(Self::open_db(replacement.path())?);
                replacement.persist(&path)?;
                Self::open_db(&path)?
            }
        };
        let slots: HashMap<_, _> = worktrees
            .iter()
            .enumerate()
            .map(|(i, (tree, full, _))| (tree.id(), (i, tree.abs_path().clone(), full.clone())))
            .collect();
        let mut hash = Sha256::new();
        hash.update(b"zed-symbol-detection-v2");
        hash.update(languages.file_detection_rules()?);
        let roots = worktrees
            .iter()
            .map(|(tree, full, _)| (tree.abs_path(), full))
            .collect::<Vec<_>>();
        let local = settings
            .local
            .iter()
            .map(|(id, path, settings)| {
                (
                    slots.get(id).map(|slot| slot.0),
                    path.as_unix_str(),
                    file_types(settings),
                )
            })
            .collect::<Vec<_>>();
        hash.update(serde_json::to_vec(&(
            roots,
            settings.modeline_lines,
            file_types(&settings.global),
            local,
        ))?);
        Ok(Self {
            db: Mutex::new(db),
            signature: hash.finalize().to_vec(),
            roots: slots,
        })
    }

    fn open_db(path: &Path) -> Result<Connection> {
        let db = Connection::open_file(path.to_str().context("invalid manifest path")?);
        anyhow::ensure!(db.persistent(), "BVSS file manifest unavailable");
        db.exec("CREATE TABLE IF NOT EXISTS files (root INTEGER, path TEXT, entry BLOB NOT NULL, PRIMARY KEY(root,path)) WITHOUT ROWID")?()?;
        db.exec(
            "CREATE TABLE IF NOT EXISTS config (id INTEGER PRIMARY KEY, signature BLOB NOT NULL)",
        )?()?;
        Ok(db)
    }

    pub(super) fn matches_roots(&self, worktrees: &[SymbolRoot]) -> bool {
        self.roots.len() == worktrees.len()
            && worktrees.iter().enumerate().all(|(i, (tree, full, _))| {
                self.roots
                    .get(&tree.id())
                    .is_some_and(|(slot, root, prefix)| {
                        *slot == i && root == tree.abs_path() && prefix == full
                    })
            })
    }

    pub(super) fn load(
        &self,
        worktrees: &[SymbolRoot],
        writers: &bellevue::Writers,
    ) -> Result<HashMap<ProjectPath, DiskIndexEntry>> {
        let mut saved = HashMap::default();
        let db = self.db.lock();
        let signature = db.select_row::<Vec<u8>>("SELECT signature FROM config WHERE id=1")?()?;
        if signature.as_ref() != Some(&self.signature) {
            return Ok(saved);
        }
        let revisions = writers.revisions();
        let rows = db.select::<(usize, String, Vec<u8>)>("SELECT root,path,entry FROM files")?()?;
        for (root, rel, bytes) in rows {
            let Some((tree, _, _)) = worktrees.get(root) else {
                continue;
            };
            let Ok(rel) =
                util::rel_path::RelPath::new(Path::new(&rel), util::paths::PathStyle::Unix)
            else {
                continue;
            };
            let Ok(entry) = serde_json::from_slice::<DiskIndexEntry>(&bytes) else {
                continue;
            };
            let absolute = tree.absolutize(&rel);
            let Some(key) = absolute.to_str() else {
                continue;
            };
            let revision = format!("{}:{}", entry.kind.grammar(), bellevue::hex(&entry.digest));
            if revisions[usize::from(entry.kind != SymbolLanguage::Cpp)].get(key) == Some(&revision)
            {
                saved.insert(
                    ProjectPath {
                        worktree_id: tree.id(),
                        path: rel.into_arc(),
                    },
                    entry,
                );
            }
        }
        Ok(saved)
    }

    pub(super) fn publish(
        &self,
        entries: &TreeMap<ProjectPath, DiskIndexEntry>,
        touched: Option<&HashSet<ProjectPath>>,
    ) -> Result<()> {
        let db = self.db.lock();
        db.with_savepoint("publish", || {
            let mut update = db.exec_bound::<(usize, String, Vec<u8>)>(
                "INSERT OR REPLACE INTO files VALUES(?,?,?)",
            )?;
            let mut remove =
                db.exec_bound::<(usize, String)>("DELETE FROM files WHERE root=? AND path=?")?;
            let mut write = |path: &ProjectPath, entry: Option<&DiskIndexEntry>| -> Result<()> {
                let Some(&(slot, _, _)) = self.roots.get(&path.worktree_id) else {
                    return Ok(());
                };
                let name = path.path.as_unix_str().to_owned();
                if let Some(entry) = entry.filter(|entry| entry.stamp.is_some()) {
                    update((slot, name, serde_json::to_vec(entry)?))
                } else {
                    remove((slot, name))
                }
            };
            let current = db.select_row::<Vec<u8>>("SELECT signature FROM config WHERE id=1")?()?;
            if let Some(touched) = touched.filter(|_| current.as_ref() == Some(&self.signature)) {
                for path in touched {
                    write(path, entries.get(path))?;
                }
            } else {
                db.exec("DELETE FROM files")?()?;
                for (path, entry) in entries.iter() {
                    write(path, Some(entry))?;
                }
            }
            if current.as_ref() != Some(&self.signature) {
                db.exec_bound::<&[u8]>("INSERT OR REPLACE INTO config VALUES(1,?)")?(
                    &self.signature,
                )?;
            }
            Ok(())
        })
    }
}
