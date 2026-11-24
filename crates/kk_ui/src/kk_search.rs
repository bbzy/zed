use super::kk_diff::{DiffOpenMode, DiffTarget, KkDiff};
use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, Global, HighlightStyle,
    ScrollHandle, StyledText, Subscription, Task, WeakEntity, Window, actions,
};
use kk_workbench::{
    ChangedFile, ChangedLine, LineKind, SearchOptions, SearchResults, Snapshot, search_diff,
};
use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use ui::{Button, ListItem, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Item, Workspace, item::ItemEvent};

actions!(
    kk_workbench,
    [
        SearchInChanges,
        SearchInRevision,
        SearchSelectionInChanges,
        PreviousSearchResult,
        NextSearchResult,
        OpenSearchResult,
        FocusSearchQuery,
        FocusSearchResults
    ]
);

const HISTORY_KEY: &str = "KKWorkbenchSearchHistory";
const HISTORY_LIMIT: usize = 20;

struct SearchHistory {
    entries: Vec<String>,
    pending: Shared<Task<()>>,
}

impl Global for SearchHistory {}

impl SearchHistory {
    fn init(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }

        let store = KeyValueStore::global(cx);
        let read = cx.background_spawn(async move {
            anyhow::Ok(
                store
                    .read_kvp(HISTORY_KEY)?
                    .map(|text| serde_json::from_str::<Vec<String>>(&text))
                    .transpose()?
                    .unwrap_or_default(),
            )
        });
        let pending = cx
            .spawn(async move |cx| {
                if let Some(entries) = read.await.log_err() {
                    cx.update(|cx| {
                        let history = cx.global_mut::<Self>();
                        for entry in entries {
                            if history.entries.len() >= HISTORY_LIMIT {
                                break;
                            }

                            if !history.entries.contains(&entry) {
                                history.entries.push(entry);
                            }
                        }
                    });
                }
            })
            .shared();
        cx.set_global(Self {
            entries: Vec::new(),
            pending,
        });
    }

    fn remember(query: &str, cx: &mut App) {
        let history = cx.global_mut::<Self>();
        if history.entries.first().is_some_and(|entry| entry == query) {
            return;
        }

        history.entries.retain(|entry| entry != query);
        history.entries.insert(0, query.to_owned());
        history.entries.truncate(HISTORY_LIMIT);
        let previous = history.pending.clone();
        let store = KeyValueStore::global(cx);
        let pending = cx
            .spawn(async move |cx| {
                previous.await;
                let entries = cx.update(|cx| cx.global::<Self>().entries.clone());
                cx.background_spawn(async move {
                    store
                        .write_kvp(HISTORY_KEY.into(), serde_json::to_string(&entries)?)
                        .await
                })
                .await
                .log_err();
            })
            .shared();
        cx.global_mut::<Self>().pending = pending;
    }
}

pub(super) struct DiffSearch {
    snapshot: Snapshot,
    target: DiffTarget,
    workspace: WeakEntity<Workspace>,
    query: Entity<Editor>,
    results_focus: FocusHandle,
    options: SearchOptions,
    lines: Arc<Vec<ChangedLine>>,
    files: HashMap<String, ChangedFile>,
    results: SearchResults,
    selected: usize,
    history: Vec<String>,
    history_index: Option<usize>,
    history_draft: String,
    completed_query: String,
    generation: u64,
    load_sequence: u64,
    loading: bool,
    data_valid: bool,
    searching: bool,
    error: Option<String>,
    cancelled: Arc<AtomicBool>,
    load_task: Task<()>,
    search_task: Task<()>,
    open_task: Task<()>,
    opening: bool,
    open_error: Option<String>,
    query_performance: Option<kk_workbench::PerformanceSpan>,
    presentation_context: Option<kk_workbench::PerformanceContext>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl DiffSearch {
    pub fn open(
        snapshot: Snapshot,
        target: DiffTarget,
        initial_query: Option<String>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let view = cx.new(|cx| {
            let mut view = Self::new(
                snapshot,
                target,
                initial_query,
                workspace.downgrade(),
                window,
                cx,
            );
            view.load(cx);
            view
        });
        workspace.update(cx, |workspace, cx| {
            if !workspace.activate_item(&view, true, true, window, cx) {
                workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
            }
        });
    }

    fn new(
        snapshot: Snapshot,
        target: DiffTarget,
        initial_query: Option<String>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        SearchHistory::init(cx);
        let query = cx.new(|cx| {
            let mut editor = Editor::auto_height(1, 6, window, cx);
            editor.set_placeholder_text("Search changed lines (↑/↓ for history)", window, cx);
            if let Some(query) = initial_query {
                editor.set_text(query, window, cx);
            }

            editor
        });
        let subscription =
            cx.subscribe_in(
                &query,
                window,
                |view: &mut Self, _, event, _, cx| match event {
                    EditorEvent::BufferEdited => {
                        if view.history_index.and_then(|index| view.history.get(index))
                            != Some(&view.query.read(cx).text(cx))
                        {
                            view.history_index = None;
                        }

                        view.search(cx);
                    }
                    EditorEvent::Blurred => {
                        view.remember(cx);
                        view.history_index = None;
                    }
                    _ => {}
                },
            );
        let results_focus = cx.focus_handle();
        let focus_subscription = cx.on_blur(&results_focus, window, |view, _, cx| {
            if view.opening {
                view.cancel_opening();
                cx.notify();
            }
        });
        Self {
            snapshot,
            target,
            workspace,
            query,
            results_focus,
            options: SearchOptions::default(),
            lines: Arc::new(Vec::new()),
            files: HashMap::new(),
            results: SearchResults::default(),
            selected: 0,
            history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            completed_query: String::new(),
            generation: 0,
            load_sequence: 0,
            loading: true,
            data_valid: false,
            searching: false,
            error: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            load_task: Task::ready(()),
            search_task: Task::ready(()),
            open_task: Task::ready(()),
            opening: false,
            open_error: None,
            query_performance: None,
            presentation_context: None,
            scroll: ScrollHandle::new(),
            _subscriptions: vec![subscription, focus_subscription],
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.load_sequence += 1;
        let sequence = self.load_sequence;
        self.cancelled.store(true, Ordering::Relaxed);
        self.loading = true;
        self.data_valid = false;
        self.error = None;
        let read = kk_workbench::remote::Read::SearchData {
            scope: self.target.scope.clone(),
        };
        let cached = self
            .snapshot
            .cached::<(Vec<ChangedLine>, Vec<ChangedFile>)>(&read);
        if let Some((lines, files)) = cached {
            self.lines = Arc::new(lines);
            self.files = files
                .into_iter()
                .map(|file| (file.path.clone(), file))
                .collect();
            self.data_valid = true;
            self.loading = false;
            self.search(cx);
        }
        let snapshot = self.snapshot.clone();
        let performance = snapshot.repository().diagnostics().start("background.searchLoad", None, serde_json::json!({"root": snapshot.repository().root(), "panel": cx.entity_id().as_u64()}));
        let snapshot = snapshot.with_performance_context(performance.context().cloned());
        let target = self.target.clone();
        self.load_task = cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let (target, _) = target.resolve(&snapshot).await?;
                    let scope = &target.scope;
                    let (lines, files) = snapshot.search_data(scope).await?;
                    anyhow::Ok((lines, files, target))
                })
                .await;
            performance.finish(
                if loaded.is_ok() { "completed" } else { "error" },
                serde_json::json!({"boundary": "search data loaded"}),
            );
            this.update(cx, |this, cx| {
                if this.load_sequence != sequence {
                    return;
                }
                this.loading = false;
                match loaded {
                    Ok((lines, files, target)) => {
                        let data_changed = !this.data_valid || *this.lines != lines;
                        this.data_valid = true;
                        this.target = target;
                        if data_changed {
                            this.lines = Arc::new(lines);
                        }
                        this.files = files
                            .into_iter()
                            .map(|file| (file.path.clone(), file))
                            .collect();
                        if data_changed {
                            this.search(cx);
                        }
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }

                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        self.cancel_opening();
        if let Some(performance) = self.query_performance.take() {
            performance.finish("superseded", serde_json::Value::Null);
        }
        self.presentation_context = None;
        self.generation += 1;
        self.cancelled.store(true, Ordering::Relaxed);
        self.cancelled = Arc::new(AtomicBool::new(false));
        self.completed_query.clear();
        if self.loading || !self.data_valid {
            return;
        }

        self.error = None;
        let query = self.query.read(cx).text(cx);
        if query.is_empty() {
            self.results = SearchResults::default();
            self.searching = false;
            cx.notify();
            return;
        }

        let generation = self.generation;
        let lines = self.lines.clone();
        let cancelled = self.cancelled.clone();
        let options = self.options;
        let diagnostics = self.snapshot.repository().diagnostics().clone();
        let performance = diagnostics.start(
            "search.query",
            None,
            serde_json::json!({"panel": cx.entity_id().as_u64(), "generation": generation}),
        );
        let context = performance.context().cloned();
        self.query_performance = Some(performance);
        let selected = self
            .results
            .indices
            .get(self.selected)
            .and_then(|index| lines.get(*index))
            .cloned();
        self.searching = true;
        self.search_task = cx.spawn(async move |this, cx| {
            let (query, result) = cx
                .background_spawn(async move {
                    let worker = diagnostics.start("search.worker", context.as_ref(), serde_json::json!({"lines": lines.len()}));
                    let result = search_diff(&lines, &query, options, &cancelled);
                    worker.finish(if result.is_ok() { "completed" } else if cancelled.load(Ordering::Relaxed) { "cancelled" } else { "error" }, serde_json::Value::Null);
                    (query, result)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }

                this.searching = false;
                let outcome = if result.is_ok() { "completed" } else { "error" };
                match result {
                    Ok(results) => {
                        this.selected = selected
                            .and_then(|selected| {
                                results.indices.iter().position(|index| {
                                    this.lines.get(*index).is_some_and(|line| {
                                        line.path == selected.path
                                            && line.kind == selected.kind
                                            && line.line_number == selected.line_number
                                            && line.content == selected.content
                                    })
                                })
                            })
                            .unwrap_or(this.selected)
                            .min(results.indices.len().saturating_sub(1));
                        this.results = results;
                        this.completed_query = query;
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }

                if let Some(performance) = this.query_performance.take() {
                    this.presentation_context = performance.context().cloned();
                    performance.finish(outcome, serde_json::json!({"resultCount": this.results.count, "boundary": "result model updated"}));
                }

                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    fn remember(&self, cx: &mut App) {
        if !self.completed_query.is_empty() {
            SearchHistory::remember(&self.completed_query, cx);
        }
    }

    fn scope_label(&self) -> String {
        let root = self.snapshot.repository().root();
        let repository = root
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_else(|| root.to_string_lossy());
        let scope = match &self.target.scope {
            kk_workbench::DiffScope::Comparison { .. } => "Comparison",
            kk_workbench::DiffScope::Change(_) => "Revision",
        };
        format!(
            "{repository} · {scope} {} · Added and removed lines",
            self.target.tab_label()
        )
    }

    fn navigate(&mut self, previous: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.query.focus_handle(cx).contains_focused(window, cx) {
            if self.history_index.is_none() {
                self.history = cx.global::<SearchHistory>().entries.clone();
                self.history_draft = self.query.read(cx).text(cx);
            }

            if self.history.is_empty() {
                return;
            }

            self.history_index = if previous {
                Some(
                    self.history_index
                        .map_or(0, |index| index + 1)
                        .min(self.history.len() - 1),
                )
            } else {
                self.history_index.and_then(|index| index.checked_sub(1))
            };
            let query = self
                .history_index
                .and_then(|index| self.history.get(index))
                .unwrap_or(&self.history_draft)
                .clone();
            self.query
                .update(cx, |editor, cx| editor.set_text(query, window, cx));
        } else if self.results_available(cx) && !self.results.indices.is_empty() {
            let selected = if previous {
                self.selected.saturating_sub(1)
            } else {
                (self.selected + 1).min(self.results.indices.len().saturating_sub(1))
            };
            self.select_result(selected, cx);
            self.scroll.scroll_to_item(self.selected);
        }
    }

    fn results_available(&self, cx: &App) -> bool {
        !self.loading
            && self.data_valid
            && !self.searching
            && self.completed_query == self.query.read(cx).text(cx)
    }

    fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.selected != index {
            self.cancel_opening();
            self.selected = index;
        }

        cx.notify();
    }

    fn cancel_opening(&mut self) {
        self.opening = false;
        self.open_error = None;
        self.open_task = Task::ready(());
    }

    fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening || !self.results_available(cx) {
            return;
        }

        let Some(line) = self
            .results
            .indices
            .get(self.selected)
            .and_then(|index| self.lines.get(*index))
            .cloned()
        else {
            return;
        };
        if !self.files.contains_key(&line.path) {
            return;
        }
        self.remember(cx);
        let panel = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).panel::<super::kk_panel::KkPanel>(cx));
        let Some(panel) = panel else {
            self.open_error = Some("KK Workbench was closed".into());
            cx.notify();
            return;
        };
        self.open_error = None;
        self.opening = true;
        cx.notify();
        let open = panel.update(cx, |panel, cx| {
            panel.open_search_diff_task(
                self.snapshot.clone(),
                self.target.clone(),
                line,
                window,
                cx,
            )
        });
        self.open_task = cx.spawn_in(window, async move |this, cx| {
            let opened = open.await;
            let activation = this
                .update_in(cx, |this, window, cx| {
                    this.opening = false;
                    cx.notify();
                    let (view, line) = match opened {
                        Ok(Some(opened)) => opened,
                        Ok(None) => return None,
                        Err(error) => {
                            this.open_error = Some(format!("{error:#}"));
                            return None;
                        }
                    };
                    let workspace = this.workspace.upgrade()?;
                    if !workspace
                        .read(cx)
                        .active_item(cx)
                        .is_some_and(|item| item.item_id() == cx.entity_id())
                        || !this.results_focus.is_focused(window)
                    {
                        return None;
                    }

                    if !view.read(cx).contains_search_hit(&line, cx) {
                        this.open_error = Some(
                            "The diff no longer shows this match. Save any edits and run the search again."
                                .into(),
                        );
                        return None;
                    }

                    Some((workspace, view, line))
                })
                .log_err()
                .flatten();
            if let Some((workspace, view, line)) = activation {
                cx.update(|window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        KkDiff::show(&view, DiffOpenMode::Open, workspace, window, cx);
                    });
                    view.update(cx, |view, cx| view.reveal_line(&line, window, cx));
                })
                .log_err();
            }
        });
    }
}

fn match_preview(text: &str, highlight: Option<Range<usize>>) -> (String, Option<Range<usize>>) {
    let Some(highlight) = highlight else {
        return (text.to_owned(), None);
    };
    let start = text[..highlight.start]
        .char_indices()
        .rev()
        .nth(7)
        .map_or(0, |(index, _)| index);
    let omission = if start == 0 { "" } else { "…" };
    let text = format!("{omission}{}", &text[start..]);
    let range = highlight.start - start + omission.len()..highlight.end - start + omission.len();
    (text, Some(range))
}

impl Drop for DiffSearch {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
impl EventEmitter<()> for DiffSearch {}
impl Focusable for DiffSearch {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
}
impl Item for DiffSearch {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!("Search Diff: {}", self.target.tab_label()).into()
    }
    fn to_item_events(_: &(), _: &mut dyn FnMut(ItemEvent)) {}
}

impl Render for DiffSearch {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let presentation = self.presentation_context.take().map(|context| {
            self.snapshot.repository().diagnostics().start(
                "search.presentation",
                Some(&context),
                serde_json::Value::Null,
            )
        });
        let scope = self.scope_label();
        let error = self.error.as_ref().or(self.open_error.as_ref());
        let results_available = self.results_available(cx);
        let status = if let Some(error) = error {
            error.clone()
        } else if self.loading {
            "Preparing diff…".into()
        } else if self.searching {
            "Searching…".into()
        } else if self.opening {
            "Opening match…".into()
        } else if self.query.read(cx).text(cx).is_empty() {
            "Type to search · ↑/↓ for history".into()
        } else if self.results.count == 0 {
            "No matches in these changes".into()
        } else {
            let count = self.results.count;
            let cap = if count > 500 {
                " · Showing first 500; refine your search"
            } else {
                ""
            };
            let keys = if self.results_focus.is_focused(window) {
                "↑/↓ to select · Double-click to open · Esc to query"
            } else {
                "Click to select · Double-click to open"
            };
            format!("{count} results{cap} · {keys}")
        };
        let mut previous_path = None;
        let mut previous_block = None;
        let rows = self
            .results
            .indices
            .iter()
            .enumerate()
            .filter(|_| results_available)
            .filter_map(|(index, &line_index)| {
                let line = self.lines.get(line_index)?;
                let starts_file = previous_path != Some(line.path.as_str());
                let starts_block = previous_block != Some(line.edit_block);
                previous_path = Some(line.path.as_str());
                previous_block = Some(line.edit_block);
                let path = line.path.clone();
                let context = line.context.clone();
                let prefix = format!(
                    "{}: {} ",
                    line.line_number,
                    if line.kind == LineKind::Added {
                        "+"
                    } else {
                        "−"
                    }
                );
                let (preview, highlight) =
                    match_preview(&line.content, self.results.highlight(line_index));
                let highlights = highlight.map(|range| {
                    (
                        (prefix.len() + range.start)..(prefix.len() + range.end),
                        HighlightStyle {
                            background_color: Some(cx.theme().colors().search_match_background),
                            ..Default::default()
                        },
                    )
                });
                let text = format!("{prefix}{preview}");
                Some(
                    v_flex()
                        .when(starts_file, |group| {
                            group.mt_3().child(
                                div()
                                    .id(("kk-search-file", index))
                                    .px_2()
                                    .child(Label::new(path.clone()).truncate())
                                    .tooltip(Tooltip::text(path)),
                            )
                        })
                        .when(starts_block && !starts_file, |group| group.mt_2())
                        .child(
                            div()
                                .when(index == 0, |row| {
                                    row.debug_selector(|| "kk-search-first-result".into())
                                })
                                .when(index + 1 == self.results.indices.len(), |row| {
                                    row.debug_selector(|| "kk-search-last-result".into())
                                })
                                .child(
                                    ListItem::new(index)
                                        .toggle_state(index == self.selected)
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(
                                                    if line.kind == LineKind::Added {
                                                        Color::Success
                                                    } else {
                                                        Color::Error
                                                    }
                                                    .color(cx),
                                                )
                                                .child(
                                                    StyledText::new(text)
                                                        .with_highlights(highlights),
                                                ),
                                        )
                                        .tooltip(Tooltip::text(context))
                                        .on_click(cx.listener(
                                            move |this, event: &ClickEvent, window, cx| {
                                                this.select_result(index, cx);
                                                window.focus(&this.results_focus, cx);
                                                if event.click_count() == 2 {
                                                    this.open_selected(window, cx);
                                                }
                                            },
                                        )),
                                ),
                        ),
                )
            })
            .collect::<Vec<_>>();
        let element =
            v_flex()
                .size_full()
                .key_context("KKDiffSearch")
                .track_focus(&self.results_focus)
                .on_action(cx.listener(|this, _: &PreviousSearchResult, window, cx| {
                    this.navigate(true, window, cx)
                }))
                .on_action(cx.listener(|this, _: &NextSearchResult, window, cx| {
                    this.navigate(false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &OpenSearchResult, window, cx| {
                    this.open_selected(window, cx)
                }))
                .on_action(cx.listener(|this, _: &FocusSearchQuery, window, cx| {
                    window.focus(&this.query.focus_handle(cx), cx);
                    cx.notify();
                }))
                .on_action(cx.listener(|this, _: &FocusSearchResults, window, cx| {
                    window.focus(&this.results_focus, cx);
                    cx.notify();
                }))
                .child(
                    div()
                        .id("kk-search-scope")
                        .px_2()
                        .pt_2()
                        .child(Label::new(scope.clone()).color(Color::Muted).truncate())
                        .tooltip(Tooltip::text(scope)),
                )
                .child(
                    h_flex()
                        .p_2()
                        .gap_1()
                        .child(div().flex_1().child(self.query.clone()))
                        .child(
                            Button::new("case", "Aa")
                                .toggle_state(self.options.case_sensitive)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.options.case_sensitive = !this.options.case_sensitive;
                                    this.search(cx);
                                    window.focus(&this.query.focus_handle(cx), cx);
                                })),
                        )
                        .child(
                            Button::new("word", "ab")
                                .toggle_state(self.options.whole_word)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.options.whole_word = !this.options.whole_word;
                                    this.search(cx);
                                    window.focus(&this.query.focus_handle(cx), cx);
                                })),
                        )
                        .child(
                            Button::new("regex", ".*")
                                .toggle_state(self.options.regex)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.options.regex = !this.options.regex;
                                    this.search(cx);
                                    window.focus(&this.query.focus_handle(cx), cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .px_2()
                        .child(Label::new(status).color(if error.is_some() {
                            Color::Error
                        } else {
                            Color::Muted
                        })),
                )
                .child(
                    v_flex()
                        .id("diff-search-results")
                        .flex_1()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .children(rows),
                );
        if let Some(presentation) = presentation {
            presentation.finish(
                "completed",
                serde_json::json!({"boundary": "GPUI element tree built"}),
            );
        }
        element
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kk_panel::remote_tests::run_kk;
    use gpui::{TestAppContext, VisualContext};
    use kk_workbench::Repository;
    use project::{FakeFs, Project};
    use settings::SettingsStore;
    use std::path::Path;
    use workspace::MultiWorkspace;

    fn bind_search_keymaps(cx: &mut App) {
        for keymap in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure(keymap, cx)
                    .expect("keymap asset"),
            );
        }
    }

    fn double_click_result(position: gpui::Point<gpui::Pixels>, cx: &mut gpui::VisualTestContext) {
        cx.simulate_event(gpui::MouseDownEvent {
            position,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            position,
            modifiers: gpui::Modifiers::none(),
            button: gpui::MouseButton::Left,
            click_count: 2,
        });
    }

    #[test]
    fn match_preview_keeps_the_hit_after_an_omitted_unicode_prefix() {
        let text = "abcdefghijklmnopqrstuvwxyz😊 up to the needle";
        let start = text.find("needle").expect("hit");
        let (preview, range) = match_preview(text, Some(start..text.len()));
        assert!(preview.starts_with('…'));
        assert_eq!(&preview[range.expect("highlight")], "needle");
    }

    #[gpui::test]
    async fn kk_search_opens_results_on_double_click(cx: &mut TestAppContext) {
        use crate::{kk_diff::KkDiff, kk_panel::KkPanel};

        let directory = crate::kk_multi_diff::tests::local_fixture(cx).await;
        let root = directory.path().join("repo");
        let contents = "old needle\n".repeat(50);
        std::fs::write(root.join("a.txt"), &contents).expect("long diff");
        cx.update(|cx| {
            bind_search_keymaps(cx);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(settings::DiffViewStyle::Unified);
                });
            });
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            &root,
            serde_json::json!({"a.txt": contents, "repo": {}, "mixed.bin": "new\0binary"}),
        )
        .await;
        let project = Project::test(fs, [root.as_path()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |view, _| view.workspace().clone());
        let panel = cx
            .update(|window, cx| KkPanel::load(workspace.downgrade(), window.to_async(cx)))
            .await
            .expect("panel");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel, window, cx);
        });
        let repository = Repository::open(&root, Path::new("kk"))
            .await
            .expect("repository");
        let snapshot = repository.snapshot(true).await.expect("snapshot");
        let revision = snapshot.exact_revision("@").await.expect("revision");
        cx.update(|window, cx| {
            DiffSearch::open(
                snapshot,
                DiffTarget::change(&revision),
                Some("old".into()),
                workspace.clone(),
                window,
                cx,
            );
        });
        let search = workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<DiffSearch>(cx).expect("search")
        });
        cx.condition(&search, |search, _| !search.loading && !search.searching)
            .await;
        let last = search.read_with(cx, |search, _| {
            assert_eq!(
                search.scope_label(),
                format!(
                    "repo · Revision {} · Added and removed lines",
                    revision.change_id
                ),
            );
            assert!(search.results.count > 50);
            search.results.indices.len() - 1
        });

        let first_position = cx
            .debug_bounds("kk-search-first-result")
            .expect("first result")
            .center();
        cx.simulate_click(first_position, gpui::Modifiers::none());
        cx.update(|window, cx| {
            assert!(search.read(cx).results_focus.is_focused(window));
            assert_eq!(search.read(cx).completed_query, "old");
        });
        search.update_in(cx, |search, window, cx| {
            search.open_selected(window, cx);
            assert!(search.opening);
            window.blur(cx);
        });
        cx.run_until_parked();
        assert!(search.read_with(cx, |search, _| !search.opening));
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<DiffSearch>(cx).is_some()
        }));
        cx.update(|_, cx| {
            cx.clear_key_bindings();
            bind_search_keymaps(cx);
            assert!(cx.key_bindings().borrow().bindings().all(|binding| {
                !matches!(
                    binding.action().name(),
                    "kk_workbench::FocusSearchResults" | "kk_workbench::OpenSearchResult"
                )
            }));
        });
        cx.simulate_click(first_position, gpui::Modifiers::none());
        cx.simulate_keystrokes("enter");
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<DiffSearch>(cx).is_some()
        }));
        double_click_result(first_position, cx);
        cx.condition(&search, |search, _| !search.opening).await;
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let item = workspace.active_item(cx).expect("first diff");
            let diff = item.act_as::<KkDiff>(cx).expect("diff");
            assert_eq!(diff.read(cx).file.path, "a.txt");
            let editor = item.act_as::<Editor>(cx).expect("diff editor");
            assert!(
                editor
                    .read(cx)
                    .selections
                    .newest_anchor()
                    .head()
                    .diff_base_anchor()
                    .is_some()
            );
        });

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.activate_item(&search, true, true, window, cx));
        });
        cx.simulate_click(first_position, gpui::Modifiers::none());
        for _ in 0..last {
            cx.simulate_keystrokes("down");
        }

        cx.run_until_parked();
        let scroll_offset = search.read_with(cx, |search, _| {
            assert_eq!(search.selected, last);
            assert!(search.scroll.offset().y < gpui::px(0.));
            search.scroll.offset()
        });
        cx.simulate_keystrokes("up");
        let position = cx
            .debug_bounds("kk-search-last-result")
            .expect("last result")
            .center();
        cx.simulate_click(position, gpui::Modifiers::none());
        assert_eq!(search.read_with(cx, |search, _| search.selected), last);
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace
                .active_item_as::<DiffSearch>(cx)),
            Some(search.clone()),
        );
        double_click_result(position, cx);
        cx.condition(&search, |search, _| !search.opening).await;
        cx.update(|window, cx| {
            let search = search.read(cx);
            assert!(
                workspace.read(cx).active_item_as::<KkDiff>(cx).is_some(),
                "double click did not open selected result: error={:?}, results focused={}",
                search.open_error,
                search.results_focus.is_focused(window),
            );
        });
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item_as::<KkDiff>(cx)
                    .expect("second diff")
                    .read(cx)
                    .file
                    .path
                    .clone()
            }),
            "repo/a.txt",
        );

        workspace.update_in(cx, |workspace, window, cx| {
            assert!(workspace.activate_item(&search, true, true, window, cx));
        });
        cx.run_until_parked();
        search.read_with(cx, |search, _| {
            assert_eq!(search.selected, last);
            assert_eq!(search.scroll.offset(), scroll_offset);
            assert_eq!(search.completed_query, "old");
        });
        cx.update(|_, cx| {
            assert_eq!(
                cx.global::<SearchHistory>()
                    .entries
                    .first()
                    .map(String::as_str),
                Some("old")
            );
        });
    }

    #[gpui::test(iterations = 3)]
    async fn kk_cache_search_data_is_available_before_background_load(cx: &mut TestAppContext) {
        let directory = crate::kk_multi_diff::tests::local_fixture(cx).await;
        let root = directory.path().join("repo");
        let (snapshot, revision) = cx
            .background_spawn(async move {
                let snapshot = Repository::open(&root, Path::new("kk"))
                    .await?
                    .snapshot(true)
                    .await?;
                let revision = snapshot.exact_revision("@").await?;
                snapshot
                    .search_data(&kk_workbench::DiffScope::Change(
                        revision.full_commit_id.clone(),
                    ))
                    .await?;
                anyhow::Ok((snapshot, revision))
            })
            .await
            .expect("cached search");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |view, _| view.workspace().clone());
        let search = cx.new_window_entity(|window, cx| {
            let mut search = DiffSearch::new(
                snapshot,
                DiffTarget::change(&revision),
                Some("new".into()),
                workspace.downgrade(),
                window,
                cx,
            );
            search.load(cx);
            assert!(!search.loading);
            assert!(search.data_valid);
            assert!(!search.lines.is_empty());
            search
        });
        cx.condition(&search, |search, _| !search.loading && !search.searching)
            .await;
        assert!(search.read_with(cx, |search, _| search.error.is_none()));
    }

    #[gpui::test(iterations = 3)]
    async fn kk_remote_search_navigation_resolves_rewritten_history_and_missing_results(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        use crate::kk_panel::{KkPanel, remote_tests::RemoteFixture};
        let fixture = RemoteFixture::create(cx, server_cx)
            .await
            .expect("remote fixture");
        run_kk(&fixture.root, &["new", "-m", "work"])
            .await
            .expect("historical source");
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            MultiWorkspace::test_new(fixture.project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |view, _| view.workspace().clone());
        let panel = cx
            .update(|window, cx| KkPanel::load(workspace.downgrade(), window.to_async(cx)))
            .await
            .expect("panel");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_panel(panel.clone(), window, cx)
        });
        let remote = fixture
            .project
            .read_with(cx, |project, cx| project.kk_workbench_client(cx))
            .expect("transport");
        let repository = remote
            .open(&fixture.root, Path::new("kk"), Default::default())
            .await
            .expect("repository");
        let snapshot = repository.snapshot(false).await.expect("initial snapshot");
        let revision = snapshot.exact_revision("@-").await.expect("source");
        let search = cx.new_window_entity(|window, cx| {
            let mut search = DiffSearch::new(
                snapshot.clone(),
                DiffTarget::change(&revision),
                Some("captured".into()),
                workspace.downgrade(),
                window,
                cx,
            );
            search.load(cx);
            search
        });
        cx.condition(&search, |search, _| !search.loading && !search.searching)
            .await;
        let hit = search.read_with(cx, |search, _| {
            assert!(search.error.is_none(), "{:?}", search.error);
            let [index] = search.results.indices.as_slice() else {
                panic!("expected one captured hit");
            };
            search.lines[*index].clone()
        });
        run_kk(&fixture.root, &["edit", &revision.revset()])
            .await
            .expect("edit source");
        std::fs::write(
            fixture.root.join("file.txt"),
            "rewritten history\ncaptured\n",
        )
        .expect("rewrite contents");
        run_kk(&fixture.root, &["new", "-m", "later work"])
            .await
            .expect("record rewrite");
        let (opened, relocated) = panel
            .update_in(cx, |panel, window, cx| {
                panel.open_search_diff_task(
                    snapshot.clone(),
                    DiffTarget::change(&revision),
                    hit.clone(),
                    window,
                    cx,
                )
            })
            .await
            .expect("open latest")
            .expect("diff");
        assert_eq!(relocated.line_number, 2);
        assert!(opened.read_with(cx, |view, cx| view.contains_search_hit(&relocated, cx)));
        search.read_with(cx, |search, _| {
            assert_eq!(search.snapshot.operation(), snapshot.operation());
            assert_eq!(search.results.count, 1);
            assert_eq!(hit.line_number, 1);
        });
        run_kk(&fixture.root, &["edit", &revision.revset()])
            .await
            .expect("edit source again");
        std::fs::write(fixture.root.join("file.txt"), "rewritten history\n")
            .expect("remove the match but retain a diff");
        run_kk(&fixture.root, &["new"])
            .await
            .expect("record removal");
        let missing = panel
            .update_in(cx, |panel, window, cx| {
                panel.open_search_diff_task(
                    snapshot,
                    DiffTarget::change(&revision),
                    hit,
                    window,
                    cx,
                )
            })
            .await;
        assert!(
            missing
                .err()
                .expect("missing result must not reopen stale contents")
                .to_string()
                .contains("Run the search again")
        );
    }

    #[gpui::test(iterations = 5)]
    async fn newer_search_and_failed_refresh_preserve_query_and_result_validity(
        cx: &mut TestAppContext,
    ) {
        cx.background_executor.allow_parking();
        let (directory, snapshot, revision) = cx
            .background_spawn(async move {
                futures_lite::future::block_on(async {
                    let directory = tempfile::tempdir()?;
                    run_kk(directory.path(), &["init", "."]).await?;
                    let snapshot = Repository::open(directory.path(), Path::new("kk"))
                        .await?
                        .snapshot(false)
                        .await?;
                    let revision = snapshot
                        .revisions(Some("@"), 1)
                        .await?
                        .pop()
                        .ok_or_else(|| anyhow::anyhow!("Missing working copy"))?;
                    anyhow::Ok((directory, snapshot, revision))
                })
            })
            .await
            .expect("prepare repository snapshot");
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({})).await;
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let original_snapshot = snapshot.clone();
        let diagnostics = original_snapshot.repository().diagnostics().clone();
        diagnostics.configure(&["perf".into()]);
        let view = cx.new_window_entity(|window, cx| {
            let mut view = DiffSearch::new(snapshot, DiffTarget::change(&revision), Some("needle".into()), workspace.downgrade(), window, cx);
            view.lines = Arc::new(kk_workbench::parse_git_diff("diff --git a/f b/f\n--- /dev/null\n+++ b/f\n@@ -0,0 +1,2 @@\n+needle\n+newer\n").expect("parse test diff"));
            view.loading = false;
            view.data_valid = true;
            view
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx)
        });
        view.update(cx, |view, cx| view.search(cx));
        let query = view.read_with(cx, |view, _| view.query.clone());
        query.update_in(cx, |query, window, cx| query.set_text("newer", window, cx));
        assert_eq!(query.read_with(cx, |query, cx| query.text(cx)), "newer");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(!view.searching);
            assert_eq!(view.results.indices, vec![1]);
            assert_eq!(view.completed_query, "newer");
        });
        view.update(cx, |view, _| view.options.regex = true);
        query.update_in(cx, |query, window, cx| query.set_text("[", window, cx));
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| {
            view.error.is_some() && !view.results_available(cx)
        }));
        assert_eq!(query.read_with(cx, |query, cx| query.text(cx)), "[");
        view.update(cx, |view, _| {
            view.data_valid = false;
            view.error = Some("Refresh failed".into());
        });
        query.update_in(cx, |query, window, cx| {
            query.set_text("retained draft", window, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.error.clone()),
            Some("Refresh failed".into())
        );
        assert_eq!(
            query.read_with(cx, |query, cx| query.text(cx)),
            "retained draft"
        );
        let comparison =
            DiffTarget::comparison("@-".into(), "@-".into(), "base".into(), Some("kkk"));
        for (target, text) in [
            (DiffTarget::change(&revision), "first independent query"),
            (comparison, "second independent query"),
        ] {
            cx.update(|window, cx| {
                DiffSearch::open(
                    original_snapshot.clone(),
                    target,
                    Some(text.into()),
                    workspace.clone(),
                    window,
                    cx,
                )
            });
        }
        assert_eq!(
            workspace.read_with(cx, |workspace, cx| workspace
                .items_of_type::<DiffSearch>(cx)
                .count()),
            3
        );
        let searches = workspace.read_with(cx, |workspace, cx| {
            workspace
                .items_of_type::<DiffSearch>(cx)
                .collect::<Vec<_>>()
        });
        for search in &searches {
            cx.condition(search, |search, _| !search.loading && !search.searching)
                .await;
        }
        assert!(
            searches
                .iter()
                .any(|search| search.read_with(cx, |search, _| {
                    search
                        .scope_label()
                        .ends_with("Comparison kkk::@ · Added and removed lines")
                        && search.completed_query == "second independent query"
                        && search.results.count == 0
                }))
        );
        for search in &searches {
            search.update(cx, |search, cx| search.remember(cx));
        }
        let history_write = cx.update(|_, cx| cx.global::<SearchHistory>().pending.clone());
        history_write.await;
        cx.update(|_, cx| {
            let store = KeyValueStore::global(cx);
            let history: Vec<String> = serde_json::from_str(
                &store
                    .read_kvp(HISTORY_KEY)
                    .expect("read history")
                    .expect("saved history"),
            )
            .expect("decode history");
            assert!(
                history
                    .iter()
                    .any(|query| query == "first independent query")
            );
            assert!(
                history
                    .iter()
                    .any(|query| query == "second independent query")
            );
        });
        cx.run_until_parked();
        assert_eq!(
            query.read_with(cx, |query, cx| query.text(cx)),
            "retained draft"
        );
        view.read_with(cx, |view, _| {
            assert_eq!(view.lines.len(), 2);
            assert!(view.options.regex);
            assert_eq!(view.snapshot.operation(), original_snapshot.operation());
        });
        let log = diagnostics.read_since(0).1;
        for stage in [
            "search.query",
            "search.worker",
            "background.searchLoad",
            "parse.searchDiff",
        ] {
            assert!(log.contains(stage), "Missing {stage}: {log}");
        }
        assert!(!log.contains("first independent query"));
        assert!(!log.contains("retained draft"));
        drop(directory);
    }
}
