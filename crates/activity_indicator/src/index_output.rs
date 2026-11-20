use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, Pixels, Window, actions,
};
use project::{LspStore, LspStoreEvent};
use search::output_view::{OutputEvent, OutputView};
use std::{collections::VecDeque, ops::Range};
use ui::prelude::*;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    tree_sitter,
    [
        /// Shows the Tree-sitter index progress and log.
        ShowIndexLog
    ]
);

const TITLE: &str = "Tree-sitter Index Log";
const PANEL_KEY: &str = "TreeSitterIndexLog";
const TRUNCATED: &str = "Earlier Tree-sitter index log entries were truncated.\n";

pub(crate) struct IndexOutput {
    view: Entity<OutputView>,
    lsp_store: Entity<LspStore>,
    position: DockPosition,
    log_range: Range<u64>,
    line_lengths: VecDeque<usize>,
    truncated: bool,
}

impl IndexOutput {
    pub(crate) fn show(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace.panel::<Self>(cx).is_none() {
            let lsp_store = workspace.project().read(cx).lsp_store();
            let panel = cx.new(|cx| Self::new(lsp_store, window, cx));
            workspace.add_panel(panel, window, cx);
        }
        workspace.focus_panel::<Self>(window, cx);
    }

    fn new(lsp_store: Entity<LspStore>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let view = cx.new(|cx| OutputView::new(TITLE, PANEL_KEY, window, cx));
        cx.subscribe(&lsp_store, |this, _, event, cx| {
            if let LspStoreEvent::SyntaxIndexProgressChanged = event {
                this.synchronize(cx);
            }
        })
        .detach();
        cx.subscribe(&view, |this, _, event, cx| match event {
            OutputEvent::Clear => this.lsp_store.update(cx, |store, cx| {
                store.clear_syntax_index_log(cx);
            }),
            OutputEvent::Close => cx.emit(PanelEvent::Close),
        })
        .detach();

        let mut this = Self {
            view,
            lsp_store,
            position: DockPosition::Bottom,
            log_range: 0..0,
            line_lengths: VecDeque::new(),
            truncated: false,
        };
        this.synchronize(cx);
        this
    }

    fn synchronize(&mut self, cx: &mut Context<Self>) {
        let store = self.lsp_store.read(cx);
        let (range, truncated, lines) = store.syntax_index_log_since(self.log_range.end);
        let removed_lines =
            (range.start - self.log_range.start).min(self.log_range.end - self.log_range.start);
        let update_prefix = removed_lines > 0 || self.truncated != truncated;
        let mut removed_bytes = if self.truncated { TRUNCATED.len() } else { 0 };
        removed_bytes += self
            .line_lengths
            .drain(..removed_lines as usize)
            .sum::<usize>();
        let mut text = String::new();
        for line in lines {
            text.push_str(&line);
            text.push('\n');
            self.line_lengths.push_back(line.len() + 1);
        }

        let status = match (store.syntax_index_status(), store.syntax_index_progress()) {
            (Some(status), Some((processed, Some(total)))) => {
                format!("{status} ({processed}/{total})")
            }
            (Some(status), _) => status,
            (None, Some((processed, Some(total)))) => {
                format!("Tree-sitter indexing… {processed}/{total}")
            }
            (None, Some(_)) => "Tree-sitter indexing…".to_owned(),
            (None, None) => "No Tree-sitter index activity recorded yet".to_owned(),
        };

        self.log_range = range;
        self.truncated = truncated;
        self.view.update(cx, |view, cx| {
            view.set_status(Some(status.into()), cx);
            if update_prefix {
                let prefix = if truncated { TRUNCATED } else { "" };
                view.replace_prefix(removed_bytes, prefix, cx);
            }
            if !text.is_empty() {
                view.append(text, cx);
            }
        });
    }
}

impl Focusable for IndexOutput {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.focus_handle(cx)
    }
}

impl EventEmitter<PanelEvent> for IndexOutput {}

impl Panel for IndexOutput {
    fn persistent_name() -> &'static str {
        TITLE
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.read(cx).editor().focus_handle(cx)
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        cx.notify();
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(240.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        None
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(TITLE)
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ShowIndexLog)
    }

    fn activation_priority(&self) -> u32 {
        0
    }
}

impl Render for IndexOutput {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.view.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ActivityIndicator;
    use gpui::{Modifiers, TestAppContext};
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use std::time::Duration;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn syntax_index_log_opens_from_status_and_keeps_results_after_completion(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({ "notes.txt": "notes" }))
            .await;
        let project = Project::test(fs, [], cx).await;
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let lock = lsp_store.read_with(cx, |store, _| store.syntax_index_build_lock_for_test());
        let guard = lock.lock().await;
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/project", true, cx)
            })
            .await
            .unwrap();
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |view, _| view.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            let indicator = ActivityIndicator::new(workspace, window, cx);
            workspace.status_bar().update(cx, |status_bar, cx| {
                status_bar.add_left_item(indicator, window, cx);
            });
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            lsp_store
                .read_with(cx, |store, _| store.syntax_index_progress())
                .is_some()
        );
        let trigger = cx.debug_bounds("activity-indicator").expect("index status");
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.run_until_parked();
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<IndexOutput>(cx))
            .expect("clicking the progress opens the index log");
        let view = panel.read_with(cx, |panel, _| panel.view.clone());
        let buffer = view.read_with(cx, |view, _| view.buffer().clone());
        assert!(
            buffer
                .read_with(cx, |buffer, _| buffer.text())
                .contains("indexing started")
        );
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<IndexOutput>(window, cx);
            workspace
                .active_pane()
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
        });

        drop(guard);
        cx.run_until_parked();
        assert_eq!(
            lsp_store.read_with(cx, |store, _| store.syntax_index_progress()),
            None
        );
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_action(Box::new(ShowIndexLog), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace.panel::<IndexOutput>(cx)),
            Some(panel)
        );
        assert!(
            buffer
                .read_with(cx, |buffer, _| buffer.text())
                .contains("0 indexed, 1 skipped")
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let clear = cx.debug_bounds("ICON-Trash").expect("clear output");
        cx.simulate_click(clear.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(buffer.read_with(cx, |buffer, _| buffer.text()).is_empty());
        assert!(
            lsp_store
                .read_with(cx, |store, _| store.syntax_index_status())
                .is_some()
        );
    }
}
