use super::*;
use crate::item::TabDocument;

#[derive(Hash, Eq, PartialEq)]
enum Family {
    Native(WorktreeId, String),
    Document(EntityId),
}

struct Candidate {
    family: Family,
    title: SharedString,
    label: SharedString,
    secondary: bool,
}

pub(super) struct Member {
    pub ix: usize,
    pub label: SharedString,
}

pub(super) struct VisibleTab {
    pub representative: usize,
    pub first: usize,
    pub title: SharedString,
    pub members: Vec<Member>,
}

impl Pane {
    pub(super) fn drop_tab_group(
        &mut self,
        drag: &DraggedTab,
        index: usize,
        pinned_row: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = drag.pane.clone();
        let destination = cx.entity();
        let split = self.drag_split_direction;
        let ids = drag.group.clone();
        let selected = drag.item.item_id();
        self.workspace
            .update(cx, |_, cx| {
                cx.defer_in(window, move |workspace, window, cx| {
                    let destination = if let Some(direction) = split {
                        workspace.split_pane(destination, direction, window, cx)
                    } else {
                        destination
                    };
                    let pane = destination.read(cx);
                    let index = index.min(pane.items.len());
                    if source == destination
                        && pane
                            .items
                            .get(index)
                            .is_some_and(|item| ids.contains(&item.item_id()))
                    {
                        return;
                    }
                    let pinned = pinned_row
                        || pane.is_tab_pinned(index)
                        || (index == 0
                            && source
                                .read(cx)
                                .index_for_item_id(selected)
                                .is_some_and(|ix| source.read(cx).is_tab_pinned(ix)));
                    let pinned_ids: HashSet<_> = pane
                        .items
                        .iter()
                        .take(pane.pinned_tab_count)
                        .map(|item| item.item_id())
                        .collect();
                    let moving_right = source == destination
                        && pane
                            .items
                            .iter()
                            .take(index)
                            .any(|item| ids.contains(&item.item_id()));
                    let insertion = pane
                        .items
                        .iter()
                        .take(index + usize::from(moving_right))
                        .filter(|item| !ids.contains(&item.item_id()))
                        .count();
                    if source != destination {
                        for id in &ids {
                            let end = destination.read(cx).items.len();
                            move_item(&source, &destination, *id, end, false, window, cx);
                        }
                    }
                    destination.update(cx, |pane, cx| {
                        let active = pane.active_item().map(|item| item.item_id());
                        let (members, mut others): (Vec<_>, Vec<_>) =
                            std::mem::take(&mut pane.items)
                                .into_iter()
                                .partition(|item| ids.contains(&item.item_id()));
                        let pinned_others = others
                            .iter()
                            .filter(|item| pinned_ids.contains(&item.item_id()))
                            .count();
                        let index = if pinned {
                            insertion.min(pinned_others)
                        } else {
                            insertion.max(pinned_others)
                        }
                        .min(others.len());
                        pane.pinned_tab_count =
                            pinned_others + if pinned { members.len() } else { 0 };
                        others.splice(index..index, members);
                        pane.items = others;
                        if let Some(index) = active.and_then(|id| pane.index_for_item_id(id)) {
                            pane.active_item_index = index;
                        }
                        if let Some(index) = pane.index_for_item_id(selected) {
                            pane.activate_item(index, true, true, window, cx);
                        }
                        cx.notify();
                    });
                });
            })
            .log_err();
    }

    pub(super) fn visible_tabs(&self, cx: &App) -> Vec<VisibleTab> {
        let documents: Vec<_> = self
            .items
            .iter()
            .map(|item| item.tab_document(cx))
            .collect();
        let previews: HashSet<_> = documents
            .iter()
            .filter_map(|doc| match doc {
                Some(TabDocument::Preview(buffer)) => Some(*buffer),
                _ => None,
            })
            .collect();
        let mut groups = HashMap::default();
        for (ix, document) in documents.into_iter().enumerate() {
            let Some(candidate) =
                document.and_then(|doc| candidate(self.items[ix].as_ref(), doc, &previews, cx))
            else {
                continue;
            };
            groups
                .entry((self.is_tab_pinned(ix), candidate.family))
                .or_insert_with(Vec::new)
                .push((ix, candidate.secondary, candidate.title, candidate.label));
        }

        let mut tabs: Vec<_> = (0..self.items.len())
            .map(|ix| {
                Some(VisibleTab {
                    representative: ix,
                    first: ix,
                    title: SharedString::default(),
                    members: Vec::new(),
                })
            })
            .collect();
        let recent: HashMap<_, _> = self
            .activation_history
            .iter()
            .map(|entry| (entry.entity_id, entry.timestamp))
            .collect();
        for ((_, family), mut group) in groups {
            let first = &group[0];
            let can_merge = match family {
                Family::Native(..) => group.iter().any(|entry| entry.3 != first.3),
                Family::Document(_) => group.iter().any(|entry| entry.1 != first.1),
            };
            if !can_merge {
                continue;
            }
            let first = first.0;
            group.sort_by_key(|entry| entry.1);
            let title = group[0].2.clone();
            let mut representative = first;
            let mut latest = None;
            let mut members = Vec::with_capacity(group.len());
            for (ix, _, _, label) in group {
                tabs[ix] = None;
                let timestamp = recent.get(&self.items[ix].item_id()).copied();
                if ix == self.active_item_index
                    || (representative != self.active_item_index && timestamp > latest)
                {
                    representative = ix;
                    latest = timestamp;
                }
                members.push(Member { ix, label });
            }
            tabs[first] = Some(VisibleTab {
                representative,
                first,
                title,
                members,
            });
        }
        tabs.into_iter().flatten().collect()
    }
}

fn candidate(
    item: &dyn ItemHandle,
    document: TabDocument,
    previews: &HashSet<EntityId>,
    cx: &App,
) -> Option<Candidate> {
    match document {
        TabDocument::Preview(buffer) => Some(Candidate {
            family: Family::Document(buffer),
            title: SharedString::default(),
            label: "Preview".into(),
            secondary: true,
        }),
        TabDocument::Source(buffer) if previews.contains(&buffer) => {
            let name = item.suggested_filename(cx);
            let path = std::path::Path::new(name.as_ref());
            let title = path.file_stem()?.to_str()?.to_owned().into();
            let label = path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| format!(".{ext}").into())
                .unwrap_or_else(|| "Source".into());
            Some(Candidate {
                family: Family::Document(buffer),
                title,
                label,
                secondary: false,
            })
        }
        TabDocument::Source(_) => {
            let path = item.project_path(cx)?;
            let extension = path.path.extension()?;
            let secondary = match extension {
                "h" | "hh" | "hpp" | "hxx" => false,
                "c" | "cc" | "cpp" | "cxx" | "m" | "mm" => true,
                _ => return None,
            };
            let (base, _) = path.path.as_unix_str().rsplit_once('.')?;
            Some(Candidate {
                family: Family::Native(path.worktree_id, base.into()),
                title: path.path.file_stem()?.to_owned().into(),
                label: format!(".{extension}").into(),
                secondary,
            })
        }
    }
}
