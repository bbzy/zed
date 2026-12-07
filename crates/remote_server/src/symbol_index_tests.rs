use crate::remote_editing_tests::init_test_with_fs;
use fs::FakeFs;
use gpui::{AppContext as _, Entity, TestAppContext};
use language::{Buffer, Language, LanguageConfig, LanguageMatcher, OffsetRangeExt};
use project::Project;
use serde_json::json;
use std::sync::Arc;
use util::rel_path::rel_path;

async fn setup(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    Entity<Project>,
    Entity<Buffer>,
    Entity<crate::HeadlessProject>,
) {
    setup_with_index(true, cx, server_cx).await
}

async fn setup_with_index(
    enabled: bool,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    Entity<Project>,
    Entity<Buffer>,
    Entity<crate::HeadlessProject>,
) {
    setup_with_tree(json!({
            "include": {"widget.hpp": "struct Widget { void reset(); int field; };"},
            "src": {
                "widget.cpp": "#include \"../include/widget.hpp\"\nvoid Widget::reset() {}",
                "main.cpp": "#include \"../include/widget.hpp\"\nvoid run(Widget widget) { widget.reset(); }"
            },
            ".gitignore": "ignored.hpp\n",
            "ignored.hpp": "struct Ignored {};"
        }), enabled, cx, server_cx).await
}

async fn setup_with_tree(
    files: serde_json::Value,
    enabled: bool,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> (
    Entity<Project>,
    Entity<Buffer>,
    Entity<crate::HeadlessProject>,
) {
    let fs = FakeFs::new(server_cx.executor());
    fs.insert_tree("/remote-symbols", files).await;
    let (project, headless) = init_test_with_fs(fs, cx, server_cx).await;
    let language = Arc::new(Language::new(
        LanguageConfig {
            name: "C++".into(),
            matcher: LanguageMatcher {
                path_suffixes: vec!["cpp".into(), "hpp".into()],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        Some(tree_sitter_cpp::LANGUAGE.into()),
    ));
    let server_languages = headless.read_with(server_cx, |project, _| project.languages.clone());
    server_languages.register_test_language(LanguageConfig {
        name: "Objective-C".into(),
        matcher: LanguageMatcher {
            path_suffixes: vec!["h".into()],
            ..Default::default()
        }
        .into(),
        ..Default::default()
    });
    assert!(
        server_languages
            .language_for_name("C++")
            .await
            .unwrap()
            .grammar()
            .is_some()
    );
    project.read_with(cx, |project, _| project.languages().add(language));
    let worktree = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/remote-symbols", true, cx)
        })
        .await
        .unwrap()
        .0;
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |store, cx| {
            store.set_symbol_worktree_enabled(worktree_id, enabled, cx)
        })
    });
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("src/main.cpp")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    (project, buffer, headless)
}

#[gpui::test]
async fn syntax_symbols_remote_follows_unique_ptr_through_ambiguous_header(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let source = "#include \"../include/holder.h\"\nusing namespace App; void Holder::run() { data->model.clear(); }";
    let (project, buffer, _) = setup_with_tree(json!({
        "include": {"holder.h": "namespace App { struct Model { void clear(); }; struct Data { Model model; }; struct Holder { std::unique_ptr<Data> data; void run(); }; }"},
        "src": {"main.cpp": source, "model.cpp": "namespace App { void Model::clear() {} }"}
    }), true, cx, server_cx).await;
    let offset = source.find("clear").unwrap();
    let targets = project
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(targets.len(), 1);
    targets[0].target.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.file().unwrap().path().as_unix_str(), "src/model.cpp");
        let range = targets[0].target.range.to_offset(&buffer.snapshot());
        assert_eq!(&buffer.text()[range], "clear");
    });
}

#[gpui::test(iterations = 10)]
async fn syntax_symbols_remote_navigation_references_and_completions(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, buffer, _) = setup(cx, server_cx).await;
    let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
    let _subscription = cx.update({
        let progress = progress.clone();
        |cx| {
            cx.subscribe(&project, move |project, event, cx| {
                if matches!(event, project::Event::SyntaxIndexProgressChanged) {
                    let value = project.read(cx).lsp_store().read(cx).syntax_index_status();
                    progress.lock().unwrap().push(value);
                }
            })
        }
    });
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    let definitions = project
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    cx.run_until_parked();
    {
        let progress = progress.lock().unwrap();
        assert!(progress.iter().all(Option::is_none));
    }
    project.read_with(cx, |project, cx| {
        let store = project.lsp_store().read(cx);
        assert!(store.syntax_index_log_since(0).2.is_empty());
    });
    assert_eq!(definitions.len(), 1);
    definitions[0].target.buffer.read_with(cx, |buffer, _| {
        assert!(buffer.text().contains("Widget::reset"));
        assert_eq!(
            &buffer.text()[definitions[0].target.range.to_offset(&buffer.snapshot())],
            "reset"
        );
    });
    let declarations = project
        .update(cx, |project, cx| project.declarations(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(declarations.len(), 1);
    declarations[0].target.buffer.read_with(cx, |buffer, _| {
        assert!(buffer.text().contains("struct Widget"))
    });
    let references = project
        .update(cx, |project, cx| project.references(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(references.len(), 3);
    assert!(references.iter().any(|location| location.buffer == buffer));
    let completions = project
        .update(cx, |project, cx| {
            project.completions(
                &buffer,
                offset + 2,
                lsp::CompletionContext {
                    trigger_kind: lsp::CompletionTriggerKind::INVOKED,
                    trigger_character: None,
                },
                cx,
            )
        })
        .await
        .unwrap();
    let completion = completions
        .iter()
        .flat_map(|response| &response.completions)
        .find(|completion| completion.new_text == "reset")
        .unwrap();
    assert_eq!(completion.kind(), Some(lsp::CompletionItemKind::METHOD));
    assert!(completion.source.server_id().is_none());
    assert!(completion.label.text.contains("reset()"));
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    assert_eq!(
        completion.replace_range.to_offset(&snapshot),
        offset..offset + 5
    );
}

#[gpui::test]
async fn syntax_symbols_remote_diff_definitions_use_the_snapshot_and_current_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, live, _) = setup(cx, server_cx).await;
    let (language, path) = live.read_with(cx, |buffer, cx| {
        (
            buffer.language().cloned().expect("C++ language"),
            project::ProjectPath::from_file(buffer.file().expect("project file").as_ref(), cx),
        )
    });
    let source_text = concat!(
        "// Historical source with different line offsets and Unicode: é\n",
        "#include \"../include/widget.hpp\"\n",
        "void historical_helper() {}\n",
        "void old_run(Widget widget) { historical_helper(); widget.reset(); }"
    );
    let historical = cx.new(|cx| {
        let mut buffer = Buffer::local(source_text, cx);
        buffer.set_language(Some(language), cx);
        buffer
    });
    let source = project::DiffDefinitionSource {
        side: project::DiffDefinitionSide::Base,
        path: Some(path),
    };

    for (name, expected_buffer) in [("historical_helper", Some(&historical)), ("reset", None)] {
        let anchor = historical.read_with(cx, |buffer, _| {
            buffer.anchor_before(source_text.rfind(name).expect("symbol use"))
        });
        let locations = project
            .update(cx, |project, cx| {
                project.diff_definitions(&historical, anchor, source.clone(), cx)
            })
            .expect("historical query")
            .await
            .expect("successful remote query")
            .expect("definition");
        let [location] = locations.as_slice() else {
            panic!("expected exactly one definition");
        };

        location.target.buffer.read_with(cx, |buffer, _| {
            let range = location.target.range.to_offset(&buffer.snapshot());
            assert_eq!(&buffer.text()[range.clone()], name);
            if let Some(expected_buffer) = expected_buffer {
                assert_eq!(&location.target.buffer, expected_buffer);
                assert_eq!(
                    range.start,
                    source_text.find(name).expect("first occurrence")
                );
            } else {
                assert!(buffer.text().contains("Widget::reset"));
            }
        });
    }

    let missing = "void old_run() { missing_symbol(); }";
    historical.update(cx, |buffer, cx| buffer.set_text(missing, cx));
    let anchor = historical.read_with(cx, |buffer, _| {
        buffer.anchor_before(missing.find("missing_symbol").expect("missing use"))
    });
    assert!(
        project
            .update(cx, |project, cx| project.diff_definitions(
                &historical,
                anchor,
                source.clone(),
                cx
            ))
            .expect("historical query")
            .await
            .expect("successful remote query")
            .is_none()
    );

    historical.update(cx, |buffer, cx| buffer.set_text(source_text, cx));
    let anchor = historical.read_with(cx, |buffer, _| {
        buffer.anchor_before(source_text.rfind("reset").expect("cross-file use"))
    });
    let stale = project
        .update(cx, |project, cx| {
            project.diff_definitions(&historical, anchor, source, cx)
        })
        .expect("historical query");
    historical.update(cx, |buffer, cx| buffer.set_text(missing, cx));
    assert!(stale.await.expect("obsolete query").is_none());

    let offset = live.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&live, offset, cx))
            .await
            .unwrap()
            .is_some()
    );
}

#[gpui::test(iterations = 10)]
async fn syntax_symbols_remote_unsaved_overlays_and_missing_symbols(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, buffer, _) = setup(cx, server_cx).await;
    let header = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/remote-symbols/include/widget.hpp", cx)
        })
        .await
        .unwrap();
    header.update(cx, |buffer, cx| {
        buffer.set_text("struct Widget { void refresh() {} };", cx)
    });
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("void run(Widget widget) { widget.refresh(); }", cx)
    });
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().find("refresh").unwrap());
    let definitions = project
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].target.buffer, header);
    for text in [
        "void run() { Ignored value; }",
        "void run() { unknown.reset(); }",
        "// reset",
    ] {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        let offset = text.find("Ignored").or_else(|| text.find("reset")).unwrap();
        assert!(
            project
                .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[gpui::test(iterations = 10)]
async fn syntax_symbols_remote_duplicate_registration_preserves_live_buffer(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, buffer, headless) = setup(cx, server_cx).await;
    let buffers = project.read_with(cx, |project, _| project.buffer_store().clone());
    let replica = project.read_with(cx, |project, _| project.replica_id());
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());
    assert_eq!(
        headless.read_with(server_cx, |project, cx| project
            .buffer_store
            .read(cx)
            .buffers()
            .count()),
        1
    );
    let state = buffer.update(cx, |buffer, cx| buffer.to_proto(cx));
    for variant in [
        rpc::proto::create_buffer_for_peer::Variant::State(state),
        rpc::proto::create_buffer_for_peer::Variant::Chunk(rpc::proto::BufferChunk {
            buffer_id: buffer_id.into(),
            operations: Vec::new(),
            is_last: true,
        }),
    ] {
        buffers
            .update(cx, |store, cx| {
                store.handle_create_buffer_for_peer(
                    client::TypedEnvelope {
                        sender_id: rpc::proto::PeerId::default(),
                        original_sender_id: None,
                        message_id: 1,
                        payload: rpc::proto::CreateBufferForPeer {
                            project_id: 0,
                            peer_id: None,
                            variant: Some(variant),
                        },
                        received_at: std::time::Instant::now(),
                    },
                    replica,
                    language::Capability::ReadWrite,
                    cx,
                )
            })
            .unwrap();
    }
    cx.run_until_parked();
    assert_eq!(
        buffers.read_with(cx, |store, _| store.get(buffer_id)),
        Some(buffer.clone())
    );
    assert!(headless.read_with(server_cx, |project, cx| {
        project.buffer_store.read(cx).has_shared_buffers()
    }));
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_some()
    );
}

#[gpui::test]
async fn syntax_symbols_remote_cancellation_reaches_server(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, buffer, _) = setup(cx, server_cx).await;
    let remote = project.read_with(cx, |project, _| project.remote_client().unwrap());
    let client = remote.read_with(cx, |remote, _| remote.proto_client());
    let request = buffer.read_with(cx, |buffer, _| rpc::proto::GetSyntaxSymbols {
        project_id: 0,
        buffer_id: buffer.remote_id().into(),
        position: Some(language::proto::serialize_anchor(&buffer.anchor_before(0))),
        version: vec![rpc::proto::VectorClockEntry {
            replica_id: 42,
            timestamp: 1,
        }],
        kind: rpc::proto::get_syntax_symbols::Kind::Definition.into(),
        trace_id: "wire-cancel".into(),
        definition_source: None,
    });
    let mut task = cx.executor().spawn({
        let client = client.clone();
        async move { client.request(request).await }
    });
    cx.run_until_parked();
    assert!(futures::poll!(&mut task).is_pending());
    client
        .send(rpc::proto::CancelSyntaxSymbols {
            project_id: 0,
            trace_id: "wire-cancel".into(),
        })
        .unwrap();
    let error = task.await.unwrap_err();
    assert!(format!("{error:#}").contains("Syntax query cancelled"));
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_some()
    );
}

#[gpui::test]
async fn syntax_symbols_remote_prebuild_keeps_heartbeat_and_file_requests_responsive(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let fs = FakeFs::new(server_cx.executor());
    let root = "/remote-index-eager";
    fs.insert_tree(root, json!({ "main.cpp": "void example() {}" }))
        .await;
    let (project, headless) = init_test_with_fs(fs, cx, server_cx).await;
    let build_lock = headless.read_with(server_cx, |headless, cx| {
        headless
            .lsp_store
            .read(cx)
            .syntax_index_build_lock_for_test()
    });
    let guard = build_lock.lock().await;
    let worktree = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(root, true, cx)
        })
        .await
        .unwrap()
        .0;
    let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |store, cx| {
            store.set_symbol_worktree_enabled(worktree_id, true, cx)
        })
    });
    cx.run_until_parked();
    server_cx
        .executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| {
        project.lsp_store().read(cx).syntax_index_status().is_none()
    }));

    assert_eq!(
        project
            .read_with(cx, |project, cx| project
                .lsp_store()
                .read(cx)
                .syntax_index_activity())
            .as_deref(),
        Some("Scanning files for BVSS")
    );

    let client = project.read_with(cx, |project, cx| {
        project.remote_client().unwrap().read(cx).proto_client()
    });
    for _ in 0..3 {
        client.request(rpc::proto::Ping {}).await.unwrap();
    }
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((worktree_id, rel_path("main.cpp")), cx)
        })
        .await
        .unwrap();
    assert_eq!(
        buffer.read_with(cx, |buffer, _| buffer.text()),
        "void example() {}"
    );
    assert!(project.read_with(cx, |project, cx| {
        project.lsp_store().read(cx).syntax_index_status().is_none()
    }));

    drop(guard);
    cx.run_until_parked();
    assert!(project.read_with(cx, |project, cx| {
        project.lsp_store().read(cx).syntax_index_status().is_none()
    }));
    assert!(project.read_with(cx, |project, cx| {
        project
            .lsp_store()
            .read(cx)
            .syntax_index_activity()
            .is_none()
    }));
}

#[gpui::test(iterations = 5)]
async fn syntax_symbols_remote_root_toggle_controls_server_prebuild(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, buffer, headless) = setup_with_index(false, cx, server_cx).await;
    let id = buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));
    let set_tree_sitter = |enabled, cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project.lsp_store().update(cx, |store, cx| {
                store.set_symbol_worktree_enabled(id, enabled, cx)
            })
        });
    };
    set_tree_sitter(false, cx);
    cx.run_until_parked();
    let store = headless.read_with(server_cx, |project, _| project.lsp_store.clone());
    let remote = project.read_with(cx, |project, _| project.remote_client().unwrap());
    let client = remote.read_with(cx, |remote, _| remote.proto_client());
    assert!(client.supports_tree_sitter_settings());
    server_cx
        .executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();
    let log = store.read_with(server_cx, |store, _| store.syntax_index_log_since(0).2);
    assert!(log.is_empty(), "{log:?}");

    let build_lock = store.read_with(server_cx, |store, _| {
        store.syntax_index_build_lock_for_test()
    });
    let guard = build_lock.lock().await;
    set_tree_sitter(true, cx);
    cx.run_until_parked();
    server_cx
        .executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();
    assert!(store.read_with(server_cx, |store, _| {
        store.syntax_index_status().is_none()
    }));

    set_tree_sitter(false, cx);
    cx.run_until_parked();
    drop(guard);
    cx.run_until_parked();
    assert!(store.read_with(server_cx, |store, _| {
        store.syntax_index_status().is_none()
    }));
    let log = store.read_with(server_cx, |store, _| store.syntax_index_log_since(0).2);
    assert!(log.is_empty());

    let (reconnected, wait_for_reconnect) = futures::channel::oneshot::channel();
    let _subscription = cx.update(|cx| {
        let mut reconnected = Some(reconnected);
        cx.subscribe(&remote, move |_, event, _| {
            if matches!(event, remote::RemoteClientEvent::Reconnected)
                && let Some(reconnected) = reconnected.take()
            {
                reconnected.send(()).unwrap();
            }
        })
    });
    remote
        .update(cx, |remote, cx| remote.simulate_disconnect(cx))
        .await;
    set_tree_sitter(true, cx);
    set_tree_sitter(false, cx);
    set_tree_sitter(true, cx);
    wait_for_reconnect.await.unwrap();
    cx.run_until_parked();

    // A delayed update from the original open must not restore the old disabled value.
    client
        .send(rpc::proto::UpdateTreeSitterSettings {
            project_id: rpc::proto::REMOTE_SERVER_PROJECT_ID,
            revision: 1,
            enabled: false,
            ..Default::default()
        })
        .unwrap();
    cx.run_until_parked();
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_some_and(|locations| !locations.is_empty())
    );
}

#[gpui::test(iterations = 5)]
async fn syntax_symbols_remote_roots_toggle_independently(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, buffer, headless) = setup(cx, server_cx).await;
    let fs = headless.read_with(server_cx, |project, _| project.fs.clone());
    let root = std::path::Path::new("/remote-symbols");
    fs.create_dir(&root.join(".zed")).await.unwrap();
    fs.write(
        &root.join(".zed/settings.json"),
        br#"{ "enable_tree_sitter": true }"#,
    )
    .await
    .unwrap();
    let other_root = std::path::Path::new("/remote-other");
    fs.create_dir(other_root).await.unwrap();
    fs.write(
        &other_root.join("main.cpp"),
        b"void other() {} void call() { other(); }",
    )
    .await
    .unwrap();
    let other_worktree = project
        .update(cx, |project, cx| {
            project.create_worktree(other_root, true, cx)
        })
        .await
        .unwrap();
    let other_id = other_worktree.read_with(cx, |worktree, _| worktree.id());
    let other_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((other_id, rel_path("main.cpp")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    let root_id = buffer.read_with(cx, |buffer, cx| buffer.file().unwrap().worktree_id(cx));

    let enabled_offset = buffer.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(
                &buffer,
                enabled_offset,
                cx
            ))
            .await
            .unwrap()
            .is_some_and(|locations| !locations.is_empty())
    );
    let disabled_offset =
        other_buffer.read_with(cx, |buffer, _| buffer.text().rfind("other").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(
                &other_buffer,
                disabled_offset,
                cx
            ))
            .await
            .unwrap()
            .is_none_or(|locations| locations.is_empty())
    );

    let remote = project.read_with(cx, |project, _| project.remote_client().unwrap());
    let (reconnected, wait_for_reconnect) = futures::channel::oneshot::channel();
    let _subscription = cx.update(|cx| {
        let mut reconnected = Some(reconnected);
        cx.subscribe(&remote, move |_, event, _| {
            if matches!(event, remote::RemoteClientEvent::Reconnected)
                && let Some(reconnected) = reconnected.take()
            {
                reconnected.send(()).unwrap();
            }
        })
    });
    remote
        .update(cx, |remote, cx| remote.simulate_disconnect(cx))
        .await;
    wait_for_reconnect.await.unwrap();
    cx.run_until_parked();
    assert!(
        project
            .update(cx, |project, cx| project.definitions(
                &buffer,
                enabled_offset,
                cx
            ))
            .await
            .unwrap()
            .is_some_and(|locations| !locations.is_empty())
    );

    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |store, cx| {
            store.refresh_symbol_worktree(root_id, true, cx)
        })
    });
    cx.run_until_parked();
    server_cx
        .executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();
    let lines = headless.read_with(server_cx, |project, cx| {
        project.lsp_store.read(cx).syntax_index_log_since(0).2
    });
    assert!(lines.is_empty());
    fs.write(&root.join(".zed/settings.json"), b"{}")
        .await
        .unwrap();
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |store, cx| {
            store.set_symbol_worktree_enabled(root_id, false, cx)
        })
    });
    cx.run_until_parked();
    assert!(
        project
            .update(cx, |project, cx| project.definitions(
                &buffer,
                enabled_offset,
                cx
            ))
            .await
            .unwrap()
            .is_none_or(|locations| locations.is_empty())
    );
}

#[gpui::test]
async fn syntax_symbols_remote_disconnect_during_sync_keeps_diagnostics_clear(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (project, _, headless) = setup(cx, server_cx).await;
    let build_lock = headless.read_with(server_cx, |headless, cx| {
        headless
            .lsp_store
            .read(cx)
            .syntax_index_build_lock_for_test()
    });
    let guard = build_lock.lock().await;
    server_cx
        .executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();

    let (client, store) = project.read_with(cx, |project, _| {
        (project.remote_client().unwrap(), project.lsp_store())
    });
    assert!(
        store
            .read_with(cx, |store, _| store.syntax_index_status())
            .is_none()
    );
    client.update(cx, |_, cx| {
        cx.emit(remote::RemoteClientEvent::Disconnected {
            server_not_running: false,
        });
    });
    cx.run_until_parked();
    let cursor = store.read_with(cx, |store, _| {
        assert_eq!(store.syntax_index_status(), None);
        assert_eq!(store.syntax_index_activity(), None);
        let (range, _, lines) = store.syntax_index_log_since(0);
        assert!(lines.is_empty());
        range.end
    });

    drop(guard);
    cx.run_until_parked();
    assert!(
        store
            .read_with(cx, |store, _| store.syntax_index_log_since(cursor).2)
            .is_empty()
    );
}

#[gpui::test]
async fn syntax_symbols_remote_releases_host_store_after_last_project_owner(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let (first, buffer, headless) = setup(cx, server_cx).await;
    let store = headless.read_with(server_cx, |project, _| project.lsp_store.downgrade());
    let second = first.clone();
    drop((first, headless));
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().rfind("reset").unwrap());
    let definitions = second
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(definitions.len(), 1);
    drop((definitions, buffer, second));
    cx.update(|_| {});
    cx.run_until_parked();
    server_cx.update(|_| {});
    server_cx.run_until_parked();
    store.assert_released();
}
