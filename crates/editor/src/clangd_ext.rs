use std::sync::Arc;

use anyhow::Context as _;
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Entity, PromptButton, PromptLevel, TaskExt,
    Window,
};
use language::Buffer;
use lsp::LanguageServerId;
use project::{Project, ProjectItem as _, ProjectPath, lsp_store::clangd_ext::CLANGD_SERVER_NAME};
use rpc::proto;
use url::Url;
use util::{
    ResultExt as _,
    paths::{PathStyle, UrlExt as _},
    rel_path::RelPath,
};
use workspace::{OpenOptions, OpenVisible};

use crate::{Editor, SwitchSourceHeader, element::register_action};

#[derive(PartialEq, Eq)]
enum FileKind {
    Source,
    Header,
}

fn file_kind(path: &RelPath) -> Option<FileKind> {
    match path.extension()? {
        "h" | "hh" | "hpp" | "hxx" => Some(FileKind::Header),
        "c" | "cc" | "cpp" | "cxx" => Some(FileKind::Source),
        _ => None,
    }
}

fn paired_paths<'a>(
    source: &RelPath,
    paths: impl Iterator<Item = &'a Arc<RelPath>>,
) -> Vec<Arc<RelPath>> {
    let Some(kind) = file_kind(source) else {
        return Vec::new();
    };
    let stem = source.file_stem();
    let source_dirs: Vec<_> = source
        .parent()
        .unwrap_or(RelPath::empty())
        .components()
        .collect();
    let mut best = (usize::MAX, usize::MAX);
    let mut matches = Vec::new();
    for path in paths {
        if path.file_stem() != stem || !file_kind(path).is_some_and(|candidate| candidate != kind) {
            continue;
        }

        let dirs: Vec<_> = path
            .parent()
            .unwrap_or(RelPath::empty())
            .components()
            .collect();
        let shared = source_dirs
            .iter()
            .zip(&dirs)
            .take_while(|(a, b)| a == b)
            .count();
        let remaining = (&source_dirs[shared..], &dirs[shared..]);
        let rank = match remaining {
            ([], []) => (0, 0),
            (["src", a @ ..], ["include", b @ ..]) | (["include", a @ ..], ["src", b @ ..])
                if a == b =>
            {
                (1, 0)
            }
            (a, b) => (2, a.len() + b.len()),
        };
        if rank < best {
            best = rank;
            matches.clear();
        }

        if rank == best {
            matches.push(path.clone());
        }
    }

    matches.sort();
    matches
}

async fn clangd_target(
    project: &Entity<Project>,
    buffer: Entity<Buffer>,
    server_id: LanguageServerId,
    style: PathStyle,
    cx: &mut AsyncWindowContext,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    let upstream = project.read_with(cx, |project, cx| {
        project.lsp_store().read(cx).upstream_client()
    });
    let url = if let Some((client, project_id)) = upstream {
        client
            .request(proto::LspExtSwitchSourceHeader {
                project_id,
                buffer_id: buffer.read_with(cx, |buffer, _| buffer.remote_id().to_proto()),
                server_id: server_id.to_proto(),
            })
            .await?
            .target_file
    } else {
        project
            .update(cx, |project, cx| {
                project.request_lsp(
                    buffer,
                    project::LanguageServerToQuery::Other(server_id),
                    project::lsp_store::lsp_ext_command::SwitchSourceHeader { server_id },
                    cx,
                )
            })
            .await?
            .0
    };
    if url.is_empty() {
        return Ok(None);
    }

    Ok(Some(
        Url::parse(&url)?
            .to_file_path_ext(style)
            .ok()
            .with_context(|| format!("Invalid clangd source/header target {url}"))?,
    ))
}

pub fn switch_source_header(
    editor: &mut Editor,
    _: &SwitchSourceHeader,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let Some((project, workspace)) = editor.project.clone().zip(editor.workspace()) else {
        return;
    };
    let Some(buffer) = editor.active_buffer(cx) else {
        return;
    };
    let source = buffer.read(cx).project_path(cx);
    let server_id =
        project
            .read(cx)
            .language_server_id_for_name(buffer.read(cx), &CLANGD_SERVER_NAME, cx);
    let style = workspace.read(cx).path_style(cx);
    cx.spawn_in(window, async move |_, cx| {
        if let Some(server_id) = server_id
            && let Some(path) = clangd_target(&project, buffer, server_id, style, cx)
                .await
                .log_err()
                .flatten()
        {
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_abs_path(
                        path,
                        OpenOptions {
                            visible: Some(OpenVisible::None),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                })?
                .await?;
            return Ok(());
        }

        let Some(source) = source else { return Ok(()) };
        let Some(tree) = project.read_with(cx, |project, cx| {
            project.worktree_for_id(source.worktree_id, cx)
        }) else {
            return Ok(());
        };
        tree.update(cx, |tree, _| tree.wait_for_snapshot(tree.scan_id()))
            .await?;
        let snapshot = tree.read_with(cx, |tree, _| tree.snapshot());
        let candidates = cx
            .background_spawn(async move {
                paired_paths(
                    &source.path,
                    snapshot.files(true, 0).map(|entry| &entry.path),
                )
            })
            .await;
        let target = match candidates.as_slice() {
            [] => return Ok(()),
            [only] => only,
            _ => {
                let mut buttons: Vec<_> = candidates
                    .iter()
                    .map(|path| PromptButton::new(path.display(style).to_string()))
                    .collect();
                buttons.push(PromptButton::cancel("Cancel"));
                let choice = cx
                    .prompt(
                        PromptLevel::Info,
                        "Choose a matching source or header file",
                        None,
                        &buttons,
                    )
                    .await;
                let Some(path) = choice.ok().and_then(|index| candidates.get(index)) else {
                    return Ok(());
                };
                path
            }
        };
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    ProjectPath {
                        worktree_id: source.worktree_id,
                        path: target.clone(),
                    },
                    None,
                    true,
                    window,
                    cx,
                )
            })?
            .await?;
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

pub fn apply_related_actions(editor: &Entity<Editor>, window: &mut Window, cx: &mut App) {
    if editor.read(cx).active_buffer(cx).is_some_and(|buffer| {
        let buffer = buffer.read(cx);
        buffer
            .file()
            .is_some_and(|file| file_kind(file.path()).is_some())
            || buffer
                .language()
                .is_some_and(|language| language.name() == "C++" || language.name() == "C")
    }) {
        register_action(editor, window, switch_source_header);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn source_header_prefers_clangd_and_recovers_from_empty_or_failed_requests(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test::editor_lsp_test_context::EditorLspTestContext;
        use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
        use project::lsp_store::lsp_ext_command::{
            LspSwitchSourceHeader, SwitchSourceHeaderResult,
        };

        crate::editor_tests::init_test(cx, |_| {});
        let mut fixture = EditorLspTestContext::new_with_adapter(
            Language::new(
                LanguageConfig {
                    name: "C++".into(),
                    matcher: LanguageMatcher {
                        path_suffixes: vec!["cpp".into()],
                        ..Default::default()
                    }
                    .into(),
                    ..Default::default()
                },
                None,
            ),
            FakeLspAdapter {
                name: "clangd",
                ..Default::default()
            },
            cx,
        )
        .await;
        let fs = fixture.update_workspace(|ws, _, cx| ws.project().read(cx).fs().as_fake());
        let dir = EditorLspTestContext::root_path().join("dir");
        fs.insert_tree(&dir, serde_json::json!({"file.h": "", "custom.h": ""}))
            .await;
        let source = fixture
            .update_workspace(|ws, _, cx| ws.active_item(cx).unwrap().project_path(cx).unwrap());
        let target = Url::from_file_path(dir.join("custom.h"))
            .unwrap()
            .to_string();
        for (answer, expected) in [
            (Ok(Some(target)), "custom.h"),
            (Ok(None), "file.h"),
            (Err("simulated request failure"), "file.h"),
        ] {
            let _requests =
                fixture.set_request_handler::<LspSwitchSourceHeader, _, _>(move |_, _, _| {
                    let result = answer
                        .clone()
                        .map(|url| url.map(SwitchSourceHeaderResult))
                        .map_err(anyhow::Error::msg);
                    async move { result }
                });
            fixture
                .update_workspace(|ws, window, cx| {
                    ws.open_path(source.clone(), None, true, window, cx)
                })
                .await
                .unwrap();
            fixture.run_until_parked();
            fixture.cx.cx.dispatch_action(SwitchSourceHeader);
            fixture.run_until_parked();
            fixture.update_workspace(|ws, _, cx| {
                let path = ws.active_item(cx).unwrap().project_path(cx).unwrap();
                assert_eq!(path.path.file_name(), Some(expected));
            });
        }
    }

    #[test]
    fn ranks_source_header_candidates_in_both_directions() {
        fn check(source: &str, candidates: &[&str], expected: &[&str]) {
            let paths: Vec<Arc<RelPath>> = candidates
                .iter()
                .map(|p| RelPath::from_unix_str(p).unwrap().into())
                .collect();
            let matches = paired_paths(RelPath::from_unix_str(source).unwrap(), paths.iter());
            assert_eq!(
                matches.iter().map(|p| p.as_unix_str()).collect::<Vec<_>>(),
                expected
            );
        }
        check(
            "src/gpu/Foo.cpp",
            &["include/gpu/Foo.h", "src/gpu/Foo.hpp", "src/gpu/Foo.h"],
            &["src/gpu/Foo.h", "src/gpu/Foo.hpp"],
        );
        check(
            "src/gpu/Foo.cxx",
            &["src/Foo.h", "include/gpu/Foo.hh"],
            &["include/gpu/Foo.hh"],
        );
        check(
            "include/gpu/Foo.hh",
            &["include/Foo.cpp", "src/gpu/Foo.cc"],
            &["src/gpu/Foo.cc"],
        );
        check(
            "lib/Foo.hxx",
            &["other/device/Foo.cpp", "Foo.c"],
            &["Foo.c"],
        );
        check("Foo.cpp", &["foo.h", "Foo.c", "Foo.rs", "Foo-extra.h"], &[]);
    }
}
