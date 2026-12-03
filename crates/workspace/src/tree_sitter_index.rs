use crate::{HideStatusItem, StatusItemView, Workspace, item::ItemHandle};
use collections::HashMap;
use db::kvp::KeyValueStore;
use gpui::{
    App, AppContext as _, Context, Entity, Global, PromptLevel, Render, Task, Window, actions,
};
use project::{Project, WorktreeId};
use ui::{Tooltip, prelude::*};
use util::ResultExt;

actions!(tree_sitter, [IncrementallyRefreshIndex, FullyRefreshIndex]);

#[derive(Clone, Copy)]
enum Operation {
    Toggle,
    Incremental,
    Full,
}

#[derive(Default)]
struct IndexPreferences {
    choices: HashMap<String, bool>,
    write: Option<Task<()>>,
}

impl Global for IndexPreferences {}

pub struct TreeSitterIndex {
    project: Entity<Project>,
    active_root: Option<WorktreeId>,
}

impl TreeSitterIndex {
    pub fn register(workspace: &mut Workspace, cx: &mut Context<Workspace>) -> Entity<Self> {
        let project = workspace.project().clone();
        let item = cx.new(|cx: &mut Context<Self>| {
            let this = Self {
                project: project.clone(),
                active_root: None,
            };
            cx.default_global::<IndexPreferences>();
            cx.observe_global::<IndexPreferences>(|this, cx| {
                for id in this.roots(cx) {
                    this.restore(id, cx);
                }
                cx.notify();
            })
            .detach();
            cx.subscribe(&project, |this, _, event, cx| match event {
                project::Event::WorktreeAdded(id) => {
                    this.restore(*id, cx);
                    cx.notify();
                }
                project::Event::WorktreeRemoved(_) | project::Event::WorktreeOrderChanged => {
                    cx.notify()
                }
                _ => {}
            })
            .detach();
            let ids: Vec<_> = project
                .read(cx)
                .visible_worktrees(cx)
                .map(|tree| tree.read(cx).id())
                .collect();
            for id in ids {
                this.restore(id, cx);
            }
            this
        });
        let incremental = item.clone();
        workspace.register_action(move |_, _: &IncrementallyRefreshIndex, window, cx| {
            incremental.update(cx, |item, cx| {
                item.select(Operation::Incremental, window, cx)
            });
        });
        let full = item.clone();
        workspace.register_action(move |_, _: &FullyRefreshIndex, window, cx| {
            full.update(cx, |item, cx| item.select(Operation::Full, window, cx));
        });
        item
    }

    fn roots(&self, cx: &App) -> Vec<WorktreeId> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                (!tree.is_single_file()).then(|| tree.id())
            })
            .collect()
    }

    fn key(&self, id: WorktreeId, cx: &App) -> Option<String> {
        let project = self.project.read(cx);
        let tree = project.worktree_for_id(id, cx)?;
        let tree = tree.read(cx);
        if !tree.is_visible() {
            return None;
        }
        let host = project
            .remote_connection_options(cx)
            .map(|opts| opts.host_key())
            .unwrap_or_else(|| "local".into());
        serde_json::to_string(&(host, tree.abs_path())).log_err()
    }

    fn restore(&self, id: WorktreeId, cx: &mut Context<Self>) {
        let Some(key) = self.key(id, cx) else {
            return;
        };
        let enabled = cx
            .global::<IndexPreferences>()
            .choices
            .get(&key)
            .copied()
            .unwrap_or_else(|| {
                KeyValueStore::global(cx)
                    .scoped("tree-sitter-index")
                    .read(&key)
                    .log_err()
                    .flatten()
                    .is_some()
            });
        let store = self.project.read(cx).lsp_store();
        if store.read(cx).symbol_worktree_enabled(id, cx) != enabled {
            store.update(cx, |store, cx| {
                store.set_symbol_worktree_enabled(id, enabled, cx)
            });
        }
    }

    fn target(&self, roots: &[WorktreeId]) -> Option<WorktreeId> {
        self.active_root
            .filter(|id| roots.contains(id))
            .or_else(|| match roots {
                [id] => Some(*id),
                _ => None,
            })
    }

    fn select(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        let roots = self.roots(cx);
        if let Some(id) = self.target(&roots) {
            self.apply(id, operation, cx);
        } else if !roots.is_empty() {
            let project = self.project.read(cx);
            let labels: Vec<_> = roots
                .iter()
                .filter_map(|id| project.worktree_for_id(*id, cx))
                .map(|tree| tree.read(cx).abs_path().display().to_string())
                .collect();
            let mut buttons: Vec<_> = labels.iter().map(String::as_str).collect();
            buttons.push("Cancel");
            let answer = window.prompt(
                PromptLevel::Info,
                "Select a project root for Tree-sitter",
                None,
                &buttons,
                cx,
            );
            cx.spawn(async move |this, cx| {
                if let Ok(index) = answer.await
                    && let Some(id) = roots.get(index)
                {
                    this.update(cx, |this, cx| this.apply(*id, operation, cx))
                        .log_err();
                }
            })
            .detach();
        }
    }

    fn apply(&self, id: WorktreeId, operation: Operation, cx: &mut Context<Self>) {
        let store = self.project.read(cx).lsp_store();
        if let Operation::Toggle = operation {
            let Some(key) = self.key(id, cx) else {
                return;
            };
            let enabled = !store.read(cx).symbol_worktree_enabled(id, cx);
            store.update(cx, |store, cx| {
                store.set_symbol_worktree_enabled(id, enabled, cx)
            });
            let db = KeyValueStore::global(cx);
            cx.update_global::<IndexPreferences, _>(|preferences, cx| {
                preferences.choices.insert(key.clone(), enabled);
                let previous = preferences.write.take();
                preferences.write = Some(cx.background_spawn(async move {
                    if let Some(previous) = previous {
                        previous.await;
                    }
                    let preferences = db.scoped("tree-sitter-index");
                    if enabled {
                        preferences.write(key, "true".into()).await
                    } else {
                        preferences.delete(key).await
                    }
                    .log_err();
                }));
            });
            cx.notify();
        } else {
            store.update(cx, |store, cx| {
                store.refresh_symbol_worktree(id, matches!(operation, Operation::Full), cx)
            });
        }
    }
}

impl Render for TreeSitterIndex {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let roots = self.roots(cx);
        let target = self.target(&roots);
        let project = self.project.read(cx);
        let enabled =
            target.is_some_and(|id| project.lsp_store().read(cx).symbol_worktree_enabled(id, cx));
        let tooltip = target
            .and_then(|id| project.worktree_for_id(id, cx))
            .map(|tree| {
                let verb = if enabled { "Disable" } else { "Enable" };
                format!(
                    "{verb} Tree-sitter symbol indexing for {}",
                    tree.read(cx).abs_path().display()
                )
            })
            .unwrap_or_else(|| "Select a project root for Tree-sitter indexing".into());
        IconButton::new("tree-sitter-index", IconName::ListTree)
            .icon_color(if enabled { Color::Accent } else { Color::Muted })
            .disabled(roots.is_empty())
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(|this, _, window, cx| this.select(Operation::Toggle, window, cx)))
    }
}

impl StatusItemView for TreeSitterIndex {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_root = item
            .and_then(|item| item.project_path(cx))
            .map(|path| path.worktree_id);
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn toggle_remembers_root_without_project_settings(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let root = std::path::Path::new("/index-toggle");
        fs.insert_tree(root, serde_json::json!({ "main.cpp": "void run() {}" }))
            .await;
        let project = Project::test(fs, [root], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let control = workspace.update(cx, TreeSitterIndex::register);
        let id = control.read_with(cx, |item, cx| item.roots(cx)[0]);
        let key = control.read_with(cx, |item, cx| item.key(id, cx).unwrap());
        let db = cx.update(|_, cx| KeyValueStore::global(cx));
        for enabled in [true, false] {
            control.update(cx, |item, cx| item.apply(id, Operation::Toggle, cx));
            cx.run_until_parked();
            assert_eq!(
                project.read_with(cx, |project, cx| project
                    .lsp_store()
                    .read(cx)
                    .symbol_worktree_enabled(id, cx)),
                enabled
            );
            assert_eq!(
                db.scoped("tree-sitter-index").read(&key).unwrap().is_some(),
                enabled
            );
        }
    }
}
