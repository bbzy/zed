use super::*;
use fs::FakeFs;
use gpui::{TestAppContext, UpdateGlobal as _};
use language::{LanguageConfig, LanguageMatcher};
use serde_json::json;
use util::rel_path::rel_path;

pub(super) fn cpp_language() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "C++".into(),
            matcher: LanguageMatcher {
                path_suffixes: vec!["cpp".into(), "hpp".into(), "h".into()],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        Some(tree_sitter_cpp::LANGUAGE.into()),
    ))
}

async fn setup(cx: &mut TestAppContext) -> (Arc<FakeFs>, Entity<Project>, Entity<Buffer>) {
    cx.update(|cx| {
        let settings = settings::SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/symbols", json!({
        "main.cpp": "#include \"widget.hpp\"\nvoid run(Widget widget) { widget.reset(); } // comment",
        "widget.hpp": "struct Widget { void reset(); int field; };"
    })).await;
    let project = Project::test(fs.clone(), [std::path::Path::new("/symbols")], cx).await;
    set_tree_sitter(&project, true, cx);
    project.read_with(cx, |project, _| project.languages().add(cpp_language()));
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/symbols/main.cpp", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();
    (fs, project, buffer)
}

#[gpui::test]
async fn incremental_refresh_finds_header_after_missed_file_events(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    let source = "#include \"texture.hpp\"\nvoid use(Texture *texture) { texture->PixelFormat(); }";
    buffer.update(cx, |buffer, cx| buffer.set_text(source, cx));
    let offset = source.find("PixelFormat").unwrap();
    let definitions = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| project.declarations(&buffer, offset, cx))
    };
    assert!(
        definitions(cx)
            .await
            .unwrap()
            .is_none_or(|targets| targets.is_empty())
    );
    fs.pause_events();
    fs.insert_file(
        "/symbols/texture.hpp",
        b"struct Texture { int PixelFormat(); };".to_vec(),
    )
    .await;
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    let refresh = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            let id = project_path(&buffer, cx).unwrap().worktree_id;
            project
                .lsp_store()
                .update(cx, |store, cx| store.refresh_symbol_worktree(id, false, cx));
        });
        scheduled_prebuild(&project, cx)
    };
    let disk = refresh(cx).await.unwrap();
    assert!(
        disk.entries
            .iter()
            .map(|(p, _)| p)
            .any(|file| file.path.as_unix_str() == "texture.hpp")
    );
    assert!(
        definitions(cx)
            .await
            .unwrap()
            .is_some_and(|targets| !targets.is_empty())
    );
    fs.pause_events();
    fs::Fs::remove_file(
        &*fs,
        std::path::Path::new("/symbols/texture.hpp"),
        Default::default(),
    )
    .await
    .unwrap();
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    assert!(
        !refresh(cx)
            .await
            .unwrap()
            .entries
            .iter()
            .map(|(p, _)| p)
            .any(|file| file.path.as_unix_str() == "texture.hpp")
    );
}

#[gpui::test]
async fn syntax_index_returns_no_definition_in_a_comment(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().find("comment").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_none()
    );
}

#[gpui::test]
async fn syntax_index_excludes_rust_local_bindings(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let source = "fn work() {} fn main() { work(); }";
    buffer.update(cx, |buffer, cx| {
        let language = Language::new(
            LanguageConfig {
                name: "Rust".into(),
                ..Default::default()
            },
            Some(language::tree_sitter_rust::LANGUAGE.into()),
        );
        buffer.set_language(Some(Arc::new(language)), cx);
        buffer.set_text(source, cx);
    });
    assert!(!project.read_with(cx, |project, cx| {
        project.supports_syntax_symbols(&buffer, cx)
    }));
    let offset = source.rfind("work").unwrap();
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_none_or(|locations| locations.is_empty())
    );
}

#[gpui::test]
async fn syntax_index_preserves_bvss_miss_for_tsx_parameter(cx: &mut TestAppContext) {
    let (fs, project, _) = setup(cx).await;
    let source = "function View(item: string) { return <div>{item}</div>; }";
    let path = "/symbols/view.tsx";
    let offset = source.rfind("item").unwrap();
    let mut native = bvss::Project::default();
    assert!(native.update(path, "1", source, "tsx"));
    assert!(
        native
            .snapshot()
            .declarations(path, offset as u32)
            .is_empty()
    );

    let language = Language::new(
        LanguageConfig {
            name: "TSX".into(),
            matcher: LanguageMatcher {
                path_suffixes: vec!["tsx".into()],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        Some(language::tree_sitter_typescript::LANGUAGE_TSX.into()),
    )
    .with_outline_query(include_str!("../../../grammars/src/tsx/outline.scm"))
    .unwrap();
    project.read_with(cx, |project, _| project.languages().add(Arc::new(language)));
    fs.insert_file(std::path::Path::new(path), source.as_bytes().to_vec())
        .await;
    let buffer = project
        .update(cx, |project, cx| project.open_local_buffer(path, cx))
        .await
        .unwrap();
    assert!(project.read_with(cx, |project, cx| {
        project.supports_syntax_symbols(&buffer, cx)
    }));
    assert!(
        project
            .update(cx, |project, cx| project.declarations(&buffer, offset, cx))
            .await
            .unwrap()
            .is_none()
    );
}

#[gpui::test(iterations = 10)]
async fn syntax_index_finishes_disk_scan_after_queries_are_cancelled(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let (first, second) = project.update(cx, |project, cx| {
        project.lsp_store.update(cx, |store, cx| {
            (
                store.prepare_symbol_index(
                    &buffer,
                    project_path(&buffer, cx),
                    Some(SymbolQueryTrace::new("definition")),
                    cx,
                ),
                store.prepare_symbol_index(
                    &buffer,
                    project_path(&buffer, cx),
                    Some(SymbolQueryTrace::new("references")),
                    cx,
                ),
            )
        })
    });
    let (first, second) = futures::join!(first, second);
    let first = first.unwrap();
    let second = second.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.disk.entries.iter().count(), 2);
    drop((first, second));

    let (build_lock, previous) = project.read_with(cx, |project, cx| {
        let store = &project.lsp_store.read(cx).symbol_index;
        let previous = store.jobs.lock().disk.clone().unwrap();
        (store.build_lock.clone(), previous)
    });
    let guard = build_lock.lock().await;
    let task = project.update(cx, |project, cx| {
        project.lsp_store.update(cx, |store, cx| {
            store.symbol_index.jobs.lock().generation += 1;
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, cx)
        })
    });
    cx.run_until_parked();
    drop(task);
    cx.run_until_parked();
    drop(guard);
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        let jobs = project.lsp_store.read(cx).symbol_index.jobs.lock();
        let current = jobs.disk.as_ref().unwrap();
        assert!(!Arc::ptr_eq(current, &previous));
        assert_eq!(current.generation.worktree, jobs.generation);
        assert_eq!(
            current.entries.iter().count(),
            previous.entries.iter().count()
        );
        assert!(
            jobs.pending
                .values()
                .all(|job| job.task.upgrade().is_none() && job.ready.upgrade().is_none())
        );
    });
}

#[gpui::test(iterations = 10)]
async fn syntax_index_reconciles_updates_without_replacing_active_build(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    let lock = project.read_with(cx, |project, cx| {
        project.lsp_store.read(cx).symbol_index.build_lock.clone()
    });
    let guard = lock.lock().await;
    let mut queries = Vec::new();
    for step in 0..3 {
        match step {
            0 => {
                fs.insert_file("/symbols/old.cpp", b"void before() {}".to_vec())
                    .await
            }
            1 => {
                fs::Fs::rename(
                    &*fs,
                    "/symbols/old.cpp".as_ref(),
                    "/symbols/new.cpp".as_ref(),
                    Default::default(),
                )
                .await
                .unwrap();
                fs.insert_file("/symbols/new.cpp", b"void latest() {}".to_vec())
                    .await;
            }
            _ => fs::Fs::remove_file(&*fs, "/symbols/widget.hpp".as_ref(), Default::default())
                .await
                .unwrap(),
        }
        fs.simulate_watcher_overflow("/symbols");
        cx.run_until_parked();
        queries.push(project.update(cx, |project, cx| {
            project.lsp_store.update(cx, |store, cx| {
                let query =
                    store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, cx);
                (
                    query,
                    store
                        .symbol_index
                        .disk_build
                        .lock()
                        .as_ref()
                        .map(|build| build.obsolete.clone()),
                )
            })
        }));
        cx.run_until_parked();
    }
    assert!(
        queries
            .windows(2)
            .all(|pair| Arc::ptr_eq(pair[0].1.as_ref().unwrap(), pair[1].1.as_ref().unwrap()))
    );
    drop(guard);
    for (query, _) in queries {
        let index = query.await.unwrap();
        let paths: Vec<_> = index
            .disk
            .entries
            .iter()
            .map(|(p, _)| p)
            .map(|path| path.path.as_unix_str())
            .collect();
        assert!(paths.contains(&"new.cpp"));
        assert!(!paths.contains(&"old.cpp"));
        assert!(!paths.contains(&"widget.hpp"));
        let (_, entry) = index
            .disk
            .entries
            .iter()
            .find(|(path, _)| path.path.as_unix_str() == "new.cpp")
            .unwrap();
        assert_eq!(
            entry.digest.as_slice(),
            Sha256::digest(b"void latest() {}").as_slice()
        );
        project.read_with(cx, |project, cx| {
            let jobs = project.lsp_store.read(cx).symbol_index.jobs.lock();
            assert_eq!(index.disk.generation.worktree, jobs.generation);
        });
    }
}

#[gpui::test]
async fn syntax_index_checks_content_after_rescan_with_unchanged_stamp(cx: &mut TestAppContext) {
    let (fs, project, _) = setup(cx).await;
    let header = std::path::Path::new("/symbols/widget.hpp");
    let clock = std::time::SystemTime::now();
    fs.set_next_mtime(clock);
    fs::Fs::write(&*fs, header, b"struct Widget {};")
        .await
        .unwrap();
    let cold = scheduled_prebuild(&project, cx).await.unwrap();
    let (path, entry) = cold
        .entries
        .iter()
        .find(|(p, _)| p.path.as_unix_str() == "widget.hpp")
        .unwrap();
    let updated = "struct Gadget {};";
    fs.set_next_mtime(clock);
    fs::Fs::write(&*fs, header, updated.as_bytes())
        .await
        .unwrap();
    fs.simulate_watcher_overflow("/symbols");
    let warm = scheduled_prebuild(&project, cx).await.unwrap();
    let current = warm.entries.get(path).unwrap();
    assert_ne!(current.digest, entry.digest);
    assert_eq!(
        current.digest.as_slice(),
        Sha256::digest(updated.as_bytes()).as_slice()
    );
}

#[gpui::test]
async fn syntax_index_stale_close_does_not_crash_or_close_other_peer(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let buffers = project.read_with(cx, |project, _| project.buffer_store().clone());
    let first = proto::PeerId::default();
    let second = proto::PeerId { owner_id: 1, id: 1 };
    for peer in [first, second] {
        buffers
            .update(cx, |store, cx| {
                store.create_buffer_for_peer(&buffer, peer, cx)
            })
            .await
            .unwrap();
    }
    let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id().to_proto());
    for peer in [first, first] {
        crate::buffer_store::BufferStore::handle_close_buffer(
            buffers.clone(),
            TypedEnvelope {
                sender_id: peer,
                original_sender_id: None,
                message_id: 1,
                payload: proto::CloseBuffer {
                    project_id: 0,
                    buffer_id,
                },
                received_at: Instant::now(),
            },
            cx.to_async(),
        )
        .await
        .unwrap();
        assert!(buffers.read_with(cx, |store, _| store.has_shared_buffers()));
    }
    let third = proto::PeerId { owner_id: 1, id: 2 };
    buffers
        .update(cx, |store, cx| {
            store.create_buffer_for_peer(&buffer, third, cx)
        })
        .await
        .unwrap();
    buffers.update(cx, |store, _| store.forget_shared_buffers_for(&second));
    assert!(buffers.read_with(cx, |store, _| store.has_shared_buffers()));
    crate::buffer_store::BufferStore::handle_close_buffer(
        buffers.clone(),
        TypedEnvelope {
            sender_id: second,
            original_sender_id: None,
            message_id: 2,
            payload: proto::CloseBuffer {
                project_id: 0,
                buffer_id,
            },
            received_at: Instant::now(),
        },
        cx.to_async(),
    )
    .await
    .unwrap();
    assert!(buffers.read_with(cx, |store, _| store.has_shared_buffers()));
    buffers.update(cx, |store, _| store.forget_shared_buffers_for(&third));
    assert!(!buffers.read_with(cx, |store, _| store.has_shared_buffers()));
}

#[gpui::test]
async fn syntax_index_cancel_releases_server_request(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let payload = buffer.read_with(cx, |buffer, _| proto::GetSyntaxSymbols {
        project_id: 0,
        buffer_id: buffer.remote_id().to_proto(),
        position: Some(language::proto::serialize_anchor(&buffer.anchor_before(0))),
        version: vec![proto::VectorClockEntry {
            replica_id: 42,
            timestamp: 1,
        }],
        kind: proto::get_syntax_symbols::Kind::Definition.into(),
        trace_id: "cancel-test".into(),
        definition_source: None,
    });
    let request_store = store.clone();
    let request = cx.spawn(async move |cx| {
        LspStore::handle_get_syntax_symbols(
            request_store,
            TypedEnvelope {
                sender_id: proto::PeerId::default(),
                original_sender_id: None,
                message_id: 1,
                payload,
                received_at: Instant::now(),
            },
            cx.clone(),
        )
        .await
    });
    cx.run_until_parked();
    assert_eq!(
        store.read_with(cx, |store, _| store
            .symbol_index
            .remote_queries
            .lock()
            .active
            .len()),
        1
    );
    LspStore::handle_cancel_syntax_symbols(
        store.clone(),
        TypedEnvelope {
            sender_id: proto::PeerId::default(),
            original_sender_id: None,
            message_id: 2,
            payload: proto::CancelSyntaxSymbols {
                project_id: 0,
                trace_id: "cancel-test".into(),
            },
            received_at: Instant::now(),
        },
        cx.to_async(),
    )
    .await
    .unwrap();
    assert!(request.await.is_err());
    assert!(store.read_with(cx, |store, _| {
        store.symbol_index.remote_queries.lock().active.is_empty()
    }));
}

#[gpui::test]
async fn syntax_index_cancellation_before_request_prevents_scan(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    LspStore::handle_cancel_syntax_symbols(
        store.clone(),
        TypedEnvelope {
            sender_id: proto::PeerId::default(),
            original_sender_id: None,
            message_id: 1,
            payload: proto::CancelSyntaxSymbols {
                project_id: 0,
                trace_id: "early-cancel".into(),
            },
            received_at: Instant::now(),
        },
        cx.to_async(),
    )
    .await
    .unwrap();
    let payload = buffer.read_with(cx, |buffer, _| proto::GetSyntaxSymbols {
        project_id: 0,
        buffer_id: buffer.remote_id().to_proto(),
        position: Some(language::proto::serialize_anchor(&buffer.anchor_before(0))),
        version: language::proto::serialize_version(&buffer.version()),
        kind: proto::get_syntax_symbols::Kind::Definition.into(),
        trace_id: "early-cancel".into(),
        definition_source: None,
    });
    assert!(
        LspStore::handle_get_syntax_symbols(
            store.clone(),
            TypedEnvelope {
                sender_id: proto::PeerId::default(),
                original_sender_id: None,
                message_id: 2,
                payload,
                received_at: Instant::now(),
            },
            cx.to_async()
        )
        .await
        .is_err()
    );
    store.read_with(cx, |store, _| {
        assert!(store.symbol_index.remote_queries.lock().active.is_empty());
        assert!(
            store
                .symbol_index
                .remote_queries
                .lock()
                .cancelled
                .is_empty()
        );
        assert!(store.symbol_index.jobs.lock().pending.is_empty());
    });
}

#[gpui::test]
async fn syntax_index_reuses_disk_documents_and_refreshes_changed_files(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    let query = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            let offset = buffer.read(cx).text().find("reset").unwrap();
            project.declarations(&buffer, offset, cx)
        })
    };
    assert!(query(cx).await.unwrap().is_some());
    let disk = |cx: &mut TestAppContext| {
        project.read_with(cx, |project, cx| {
            project
                .lsp_store
                .read(cx)
                .symbol_index
                .jobs
                .lock()
                .disk
                .clone()
                .unwrap()
        })
    };
    let first = disk(cx);
    cx.run_until_parked();
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    let cursor = lsp_store.read_with(cx, |store, _| {
        let (range, _, lines) = store.syntax_index_log_since(0);
        assert!(lines.is_empty());
        assert_eq!(store.syntax_index_status(), None);
        range.end
    });
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.set_user_settings(r#"{"tab_size": 8}"#, cx).unwrap();
        });
    });
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
    assert!(query(cx).await.unwrap().is_some());
    assert!(Arc::ptr_eq(&first, &disk(cx)));

    fs.insert_file(
        std::path::Path::new("/symbols/widget.hpp"),
        "struct Widget { void refresh(); };".into(),
    )
    .await;
    cx.run_until_parked();
    assert!(query(cx).await.unwrap().is_none());
    let next = disk(cx);
    cx.run_until_parked();
    lsp_store.read_with(cx, |store, _| {
        let (_, _, lines) = store.syntax_index_log_since(cursor);
        assert!(lines.is_empty());
        assert_eq!(next.source_reads, 1);
    });
    assert!(!Arc::ptr_eq(&first, &next));
    let before = first
        .entries
        .iter()
        .find(|(path, _)| path.path.as_unix_str() == "main.cpp")
        .unwrap();
    let after = next.entries.get(before.0).unwrap();
    assert_eq!(before.1.digest, after.digest);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{"modeline_lines": 0}"#, cx)
                .unwrap();
        });
    });
    assert!(query(cx).await.unwrap().is_none());
    assert_ne!(next.generation.settings, disk(cx).generation.settings);
}

#[gpui::test]
async fn syntax_index_rejects_an_anchor_from_another_buffer(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let other = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/symbols/widget.hpp", cx)
        })
        .await
        .unwrap();
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let request = proto::GetSyntaxSymbols {
        project_id: 0,
        buffer_id: buffer.read_with(cx, |buffer, _| buffer.remote_id().into()),
        position: Some(other.read_with(cx, |buffer, _| {
            language::proto::serialize_anchor(&buffer.anchor_before(1))
        })),
        version: buffer.read_with(cx, |buffer, _| {
            language::proto::serialize_version(&buffer.version())
        }),
        kind: proto::get_syntax_symbols::Kind::Definition.into(),
        trace_id: "wrong-buffer".into(),
        definition_source: None,
    };
    let error = LspStore::handle_get_syntax_symbols(
        store,
        TypedEnvelope {
            sender_id: proto::PeerId::default(),
            original_sender_id: None,
            message_id: 1,
            payload: request,
            received_at: Instant::now(),
        },
        cx.to_async(),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not resolve in the source buffer")
    );
}

#[gpui::test]
async fn syntax_index_dropping_remote_query_sends_cancel(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    #[derive(Default)]
    struct PendingQuery {
        request_id: Option<String>,
        finish: Option<futures::channel::oneshot::Sender<()>>,
        cancelled: bool,
    }

    for context in [&mut *cx, &mut *server_cx] {
        context.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    }
    let (options, server, guard) = remote::RemoteClient::fake_server(cx, server_cx);
    let pending_query = server_cx.new(|_| PendingQuery::default());
    server.add_request_handler(
        pending_query.downgrade(),
        |_, _: TypedEnvelope<proto::Ping>, _| async { Ok(proto::Ack {}) },
    );
    server.add_entity_request_handler(
        |query: Entity<PendingQuery>,
         request: TypedEnvelope<proto::GetSyntaxSymbols>,
         mut cx| async move {
            let (finish, finished) = futures::channel::oneshot::channel();
            query.update(&mut cx, |query, _| {
                query.request_id = Some(request.payload.trace_id);
                query.finish = Some(finish);
            });
            finished.await?;
            anyhow::bail!("Cancelled test query");
        },
    );
    server.add_entity_message_handler(
        |query: Entity<PendingQuery>,
         cancel: TypedEnvelope<proto::CancelSyntaxSymbols>,
         mut cx| async move {
            query.update(&mut cx, |query, _| {
                assert_eq!(query.request_id.as_deref(), Some(cancel.payload.trace_id.as_str()));
                query.cancelled = true;
                query.finish.take().unwrap().send(()).unwrap();
            });
            Ok(())
        },
    );
    server.subscribe_to_entity(0, &pending_query);
    drop(guard);

    let remote = remote::RemoteClient::connect_mock(options, cx).await;
    let client = remote.read_with(cx, |remote, _| remote.proto_client());
    assert!(client.supports_syntax_symbols());
    let trace = SymbolQueryTrace::new("definition");
    let request = proto::GetSyntaxSymbols {
        trace_id: trace.0.id.clone(),
        ..Default::default()
    };
    let task = cx.update(|cx| send_remote_symbol_query(client, request, trace, cx));
    cx.run_until_parked();
    assert!(pending_query.read_with(server_cx, |query, _| query.finish.is_some()));

    drop(task);
    cx.run_until_parked();
    assert!(pending_query.read_with(server_cx, |query, _| query.cancelled));
}

#[gpui::test]
async fn syntax_index_reconciles_deleted_and_recreated_modeline_files(cx: &mut TestAppContext) {
    let (fs, project, _) = setup(cx).await;
    let header = std::path::Path::new("/symbols/marked.data");
    let source = b"// -*- mode: C++; -*-\nstruct Marked {};";
    fs.insert_file(header, source.to_vec()).await;
    cx.run_until_parked();
    let disk = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(
        disk.entries
            .iter()
            .map(|(p, _)| p)
            .any(|p| p.path.as_unix_str() == "marked.data")
    );
    fs::Fs::remove_file(fs.as_ref(), header, Default::default())
        .await
        .unwrap();
    let deleted = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(
        !deleted
            .entries
            .iter()
            .map(|(p, _)| p)
            .any(|p| p.path.as_unix_str() == "marked.data")
    );
    fs.insert_file(header, source.to_vec()).await;
    let recovered = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(
        recovered
            .entries
            .iter()
            .map(|(p, _)| p)
            .any(|p| p.path.as_unix_str() == "marked.data")
    );
}

#[gpui::test]
async fn failed_full_refresh_reports_the_error_and_recovers(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    let dir = std::path::Path::new("/symbols/transient");
    fs.insert_tree(dir, json!({"target.hpp": "struct Previous {};"}))
        .await;
    let previous = scheduled_prebuild(&project, cx).await.unwrap();
    let id = project.read_with(cx, |_, cx| project_path(&buffer, cx).unwrap().worktree_id);
    let target = ProjectPath {
        worktree_id: id,
        path: rel_path("transient/target.hpp").into(),
    };
    let revision = previous.entries.get(&target).unwrap().digest;
    let refresh = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            project
                .lsp_store
                .update(cx, |store, cx| store.refresh_symbol_worktree(id, true, cx))
        });
        scheduled_prebuild(&project, cx)
    };

    fs.pause_events();
    fs.before_read_dir(dir, {
        let fs = fs.clone();
        async move {
            fs::Fs::remove_dir(
                fs.as_ref(),
                dir,
                fs::RemoveOptions {
                    recursive: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        .boxed()
    });
    let failed = refresh(cx).await.unwrap();
    assert!(failed.warning.is_some());
    assert_eq!(failed.entries.get(&target).unwrap().digest, revision);
    project.read_with(cx, |project, cx| {
        assert!(project.lsp_store.read(cx).syntax_index_status().is_some())
    });
    fs.insert_tree(dir, json!({"target.hpp":"struct Recovered {};"}))
        .await;
    fs.clear_buffered_events();
    fs.unpause_events_and_flush();
    let recovered = refresh(cx).await.unwrap();
    assert!(recovered.warning.is_none());
    assert_ne!(recovered.entries.get(&target).unwrap().digest, revision);
    project.read_with(cx, |project, cx| {
        assert!(project.lsp_store.read(cx).syntax_index_status().is_none())
    });
}

#[gpui::test]
async fn syntax_index_keeps_clean_overlays_and_avoids_navigation_from_an_incomplete_index(
    cx: &mut TestAppContext,
) {
    let (_, project, buffer) = setup(cx).await;
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let header = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/symbols/widget.hpp", cx)
        })
        .await
        .unwrap();
    let prepared = store
        .update(cx, |store, cx| {
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, cx)
        })
        .await
        .unwrap();
    let header_path = project.read_with(cx, |_, cx| project_path(&header, cx).unwrap());
    store.read_with(cx, |store, _| {
        let mut jobs = store.symbol_index.jobs.lock();
        let disk = jobs.disk.as_ref().unwrap();
        jobs.disk = Some(Arc::new(DiskIndex {
            manifest: None,
            incomplete: false,
            warning: None,
            watches: Default::default(),
            bellevue: None,
            generation: disk.generation,
            entries: disk.entries.clone(),
            retry_after: None,
            failed_files: [(header_path, SymbolLanguage::Cpp)].into_iter().collect(),
            failed_grammars: HashSet::default(),
            source_reads: 0,
            build_thread: disk.build_thread,
        }));
    });
    drop(prepared);

    let source = "#include \"widget.hpp\"\nvoid run(Widget widget) { int local = 0; ++local; widget.reset(); }";
    buffer.update(cx, |buffer, cx| buffer.set_text(source, cx));
    let definitions = |name: &str, cx: &mut TestAppContext| {
        let offset = source.rfind(name).unwrap();
        project.update(cx, |project, cx| project.definitions(&buffer, offset, cx))
    };
    assert!(definitions("reset", cx).await.unwrap().is_none());
    assert!(definitions("local", cx).await.unwrap().is_none());
    drop(header);
}

#[gpui::test]
async fn syntax_index_survives_lazy_load_and_caches_unavailable_grammars(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.register_test_language(LanguageConfig {
        name: "JavaScript".into(),
        ..Default::default()
    });
    let loader_ready = Arc::new(AtomicBool::new(false));
    let typescript = LanguageConfig {
        name: "TypeScript".into(),
        grammar: Some("test-grammar".into()),
        ..Default::default()
    };
    languages.register_native_grammars([("test-grammar", tree_sitter_cpp::LANGUAGE)]);
    languages.register_language(
        typescript.name.clone(),
        typescript.grammar.clone(),
        typescript.matcher.clone(),
        false,
        None,
        Arc::new({
            let loader_ready = loader_ready.clone();
            move || {
                let config = typescript.clone();
                let ready = loader_ready.load(Ordering::Acquire);
                async move {
                    anyhow::ensure!(ready, "test language not readable yet");
                    Ok(language::LoadedLanguage {
                        config,
                        queries: Default::default(),
                        context_provider: None,
                        toolchain_provider: None,
                        manifest_name: None,
                    })
                }
                .boxed()
            }
        }),
    );
    let version = languages.version();
    let configuration_version = languages.language_configuration_version();
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let prepare = |cx: &mut TestAppContext| {
        store.update(cx, |store, cx| {
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, cx)
        })
    };
    let first = prepare(cx).await.unwrap();
    assert!(first.complete);
    assert!(languages.version() > version);
    assert_eq!(
        languages.language_configuration_version(),
        configuration_version
    );

    let first_disk = store.read_with(cx, |store, _| {
        store.symbol_index.jobs.lock().disk.clone().unwrap()
    });
    assert!(
        first_disk
            .failed_grammars
            .contains(&SymbolLanguage::TypeScript)
    );
    drop(first);
    let second = prepare(cx).await.unwrap();
    assert!(second.complete);
    store.read_with(cx, |store, _| {
        let jobs = store.symbol_index.jobs.lock();
        assert!(Arc::ptr_eq(jobs.disk.as_ref().unwrap(), &first_disk));
    });
    drop(second);

    loader_ready.store(true, Ordering::Release);
    assert!(
        languages
            .language_for_name("TypeScript")
            .await
            .unwrap()
            .grammar()
            .is_some()
    );
    assert_eq!(
        languages.language_configuration_version(),
        configuration_version
    );
    assert!(prepare(cx).await.unwrap().complete);
    store.read_with(cx, |store, _| {
        let jobs = store.symbol_index.jobs.lock();
        let disk = jobs.disk.as_ref().unwrap();
        assert!(!Arc::ptr_eq(disk, &first_disk));
        assert!(disk.failed_grammars.is_empty());
    });
}

#[gpui::test]
async fn syntax_index_rejects_a_scan_after_relevant_settings_change(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let build_lock = store.read_with(cx, |store, _| store.symbol_index.build_lock.clone());
    let guard = build_lock.lock().await;
    let task = store.update(cx, |store, cx| {
        store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, cx)
    });
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{"modeline_lines": 0}"#, cx)
                .unwrap();
        });
    });
    cx.run_until_parked();
    drop(guard);
    assert!(task.await.is_err());
    store.read_with(cx, |store, _| {
        assert!(store.symbol_index.jobs.lock().disk.is_none());
    });
}

#[gpui::test]
async fn syntax_index_finds_symbols_past_two_mib_in_deferred_directories(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    cx.update(|cx| {
        SettingsStore::update_global(cx, |settings, cx| {
            settings
                .set_user_settings(r#"{"file_scan_depth": 1}"#, cx)
                .unwrap();
        });
    });
    let path = std::path::Path::new("/symbols/deep/generated/widget.hpp");
    let padding = " ".repeat(2 * 1024 * 1024 + 1);
    fs.insert_tree(
        "/symbols/deep",
        json!({
            "generated": {"widget.hpp": format!("{padding}void nested_symbol() {{}}")}
        }),
    )
    .await;
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        let worktree_store = project.worktree_store().read(cx);
        let worktree = worktree_store.worktrees().next().unwrap().read(cx);
        assert!(
            worktree
                .entry_for_path(rel_path("deep/generated/widget.hpp"))
                .is_none()
        );
    });

    assert_eq!(
        fs.watched_paths()
            .iter()
            .filter(|path| path.as_path() == std::path::Path::new("/symbols"))
            .count(),
        1
    );
    let cold = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(
        cold.entries
            .iter()
            .map(|(p, _)| p)
            .any(|path| { path.path.as_ref() == rel_path("deep/generated/widget.hpp") })
    );
    assert_eq!(
        fs.watched_paths()
            .iter()
            .filter(|path| path.as_path() == std::path::Path::new("/symbols"))
            .count(),
        1
    );

    let added = "/symbols/deep/generated/added.hpp";
    fs.insert_file(added, b"struct Added {};".to_vec()).await;
    let updated = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(
        updated
            .entries
            .iter()
            .any(|(p, _)| p.path.as_unix_str() == "deep/generated/added.hpp")
    );
    assert_eq!(updated.source_reads, 1);
    fs.insert_file("/symbols/deep/generated/.gitignore", b"added.hpp".to_vec())
        .await;
    let filtered = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(
        !filtered
            .entries
            .iter()
            .any(|(p, _)| p.path.as_unix_str() == "deep/generated/added.hpp")
    );
    project.read_with(cx, |project, cx| {
        let trees = project.worktree_store().read(cx);
        assert!(
            trees
                .worktrees()
                .next()
                .unwrap()
                .read(cx)
                .entry_for_path(rel_path("deep/generated/added.hpp"))
                .is_none()
        );
    });

    let rescanned_deep_directory = Arc::new(AtomicBool::new(false));
    fs.before_read_dir("/symbols/deep/generated", {
        let rescanned_deep_directory = rescanned_deep_directory.clone();
        async move { rescanned_deep_directory.store(true, Ordering::Relaxed) }.boxed()
    });
    fs.simulate_watcher_overflow("/symbols");
    let refreshed = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(rescanned_deep_directory.load(Ordering::Relaxed));
    assert!(
        refreshed
            .entries
            .iter()
            .map(|(p, _)| p)
            .any(|path| { path.path.as_ref() == rel_path("deep/generated/widget.hpp") })
    );

    let source = "void run() { nested_symbol(); }";
    buffer.update(cx, |buffer, cx| buffer.set_text(source, cx));
    let offset = source.find("nested_symbol").unwrap();
    let links = project
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(links.len(), 1);
    links[0].target.buffer.read_with(cx, |buffer, cx| {
        assert_eq!(
            buffer.file().unwrap().file_system_abs_path(cx).unwrap(),
            path
        );
        assert!(buffer.text().len() > 2 * 1024 * 1024);
    });

    let source = format!(
        "{padding}void unsaved_symbol() {{}}
void run() {{ unsaved_symbol(); }}"
    );
    let offset = source.rfind("unsaved_symbol").unwrap();
    buffer.update(cx, |buffer, cx| buffer.set_text(source, cx));
    let links = project
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target.buffer, buffer);
}

fn scheduled_prebuild(project: &Entity<Project>, cx: &mut TestAppContext) -> Shared<DiskTask> {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        project
            .lsp_store
            .read(cx)
            .symbol_index
            .disk_build
            .lock()
            .as_ref()
            .expect("project opening schedules an index")
            .task
            .clone()
    })
}

fn set_tree_sitter(project: &Entity<Project>, enabled: bool, cx: &mut TestAppContext) {
    project.update(cx, |project, cx| {
        let id = project.visible_worktrees(cx).next().unwrap().read(cx).id();
        project.lsp_store().update(cx, |store, cx| {
            store.set_symbol_worktree_enabled(id, enabled, cx)
        });
    });
}

#[gpui::test]
async fn syntax_index_root_toggle_cancels_prebuild_and_resumes(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let store = project.read_with(cx, |project, _| project.lsp_store());
    let build_lock = store.read_with(cx, |store, _| store.syntax_index_build_lock_for_test());
    let guard = build_lock.lock().await;
    let pending = scheduled_prebuild(&project, cx);
    assert!(store.read_with(cx, |store, _| store.syntax_index_activity().is_some()));

    set_tree_sitter(&project, false, cx);
    assert!(store.read_with(cx, |store, _| store.syntax_index_status().is_none()));
    assert!(!project.read_with(cx, |project, cx| {
        project.supports_syntax_symbols(&buffer, cx)
    }));
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().find("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.declarations(&buffer, offset, cx))
            .await
            .unwrap()
            .is_none_or(|locations| locations.is_empty())
    );
    assert!(pending.await.is_err());
    assert!(store.read_with(cx, |store, _| store.syntax_index_activity().is_none()));
    drop(guard);

    set_tree_sitter(&project, true, cx);
    assert!(scheduled_prebuild(&project, cx).await.is_ok());
    assert!(
        project
            .update(cx, |project, cx| project.declarations(&buffer, offset, cx))
            .await
            .unwrap()
            .is_some_and(|locations| !locations.is_empty())
    );
}

#[gpui::test]
async fn syntax_index_uses_only_explicitly_enabled_roots(cx: &mut TestAppContext) {
    let (fs, project, parent_buffer) = setup(cx).await;
    fs.insert_tree(
        "/symbols/child",
        json!({
            ".zed": { "settings.json": r#"{ "enable_tree_sitter": false }"# },
            "nested.cpp": "void nested() {}"
        }),
    )
    .await;
    fs.insert_tree(
        "/symbols/.zed",
        json!({ "settings.json": r#"{ "enable_tree_sitter": true }"# }),
    )
    .await;
    fs.insert_tree("/other", json!({ "other.cpp": "void other() {}" }))
        .await;
    let other = project
        .update(cx, |project, cx| {
            project.create_worktree("/other", true, cx)
        })
        .await
        .unwrap();
    let other_id = other.read_with(cx, |worktree, _| worktree.id());
    let other_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((other_id, rel_path("other.cpp")), cx)
        })
        .await
        .unwrap();
    let nested_buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/symbols/child/nested.cpp", cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        assert!(project.supports_syntax_symbols(&parent_buffer, cx));
        assert!(project.supports_syntax_symbols(&nested_buffer, cx));
        assert!(!project.supports_syntax_symbols(&other_buffer, cx));
    });

    let child = project
        .update(cx, |project, cx| {
            project.create_worktree("/symbols/child", true, cx)
        })
        .await
        .unwrap();
    let child_id = child.read_with(cx, |worktree, _| worktree.id());
    let child_buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((child_id, rel_path("nested.cpp")), cx)
        })
        .await
        .unwrap();
    cx.run_until_parked();

    project.read_with(cx, |project, cx| {
        assert!(!project.supports_syntax_symbols(&child_buffer, cx));
        assert!(project.supports_syntax_symbols(&nested_buffer, cx));
    });
    project.update(cx, |project, cx| {
        let anchor = child_buffer.read(cx).snapshot().anchor_before(6);
        assert!(
            project
                .diff_definitions(
                    &child_buffer,
                    anchor,
                    DiffDefinitionSource {
                        side: DiffDefinitionSide::Historical,
                        path: Some((child_id, rel_path("nested.cpp")).into()),
                    },
                    cx,
                )
                .is_none()
        );
    });

    other_buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "void overlay_target() {}\n")], None, cx);
    });
    let prepared = project
        .update(cx, |project, cx| {
            project.lsp_store.update(cx, |store, cx| {
                store.prepare_symbol_index(
                    &parent_buffer,
                    project_path(&parent_buffer, cx),
                    None,
                    cx,
                )
            })
        })
        .await
        .unwrap();
    let parent_id = project.read_with(cx, |_, cx| {
        project_path(&parent_buffer, cx).unwrap().worktree_id
    });
    assert!(
        prepared
            .disk
            .entries
            .iter()
            .map(|(p, _)| p)
            .all(|path| path.worktree_id == parent_id)
    );
    drop(prepared);

    set_tree_sitter(&project, false, cx);
    assert!(!project.read_with(cx, |project, cx| {
        project.supports_syntax_symbols(&parent_buffer, cx)
    }));
}

#[gpui::test]
async fn syntax_index_bvss_queries_without_source_archive(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let source = "void call() { archived_target(); i(); }";
    let offset = source.find("archived_target").unwrap();
    std::fs::write(root.join("main.cpp"), source).unwrap();
    std::fs::write(root.join("zz_target.cpp"), "void archived_target() {}").unwrap();
    let padding = " ".repeat(2 * 1024 * 1024 + 1);
    for file in 0..33 {
        std::fs::write(
            root.join(format!("padding_{file:02}.cpp")),
            format!("{padding}void padding_{file}() {{}}"),
        )
        .unwrap();
    }
    let project = Project::test(fs::RealFs::new(cx.executor()), [root.as_path()], cx).await;
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    assert!(!root.join(".tree-sitter").exists());
    set_tree_sitter(&project, true, cx);
    project.read_with(cx, |project, _| project.languages().add(cpp_language()));
    let cold = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(cold.source_reads >= 35);
    assert_ne!(cold.build_thread, std::thread::current().id());
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer(root.join("main.cpp"), cx)
        })
        .await
        .unwrap();
    let definitions = project
        .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(definitions.len(), 1);
    definitions[0].target.buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "void archived_target() {}");
    });
    let references = project
        .update(cx, |project, cx| project.references(&buffer, offset, cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(references.len(), 2);
    let miss = source.find("i();").unwrap();
    let result = project
        .update(cx, |project, cx| project.definitions(&buffer, miss, cx))
        .await
        .unwrap();
    assert!(result.is_none_or(|targets| targets.is_empty()));
    assert!(!root.join(".tree-sitter").exists());
}

fn register_objc_headers(project: &Entity<Project>, cx: &TestAppContext) {
    project.read_with(cx, |project, _| {
        project.languages().register_test_language(LanguageConfig {
            name: "Objective-C".into(),
            matcher: LanguageMatcher {
                path_suffixes: vec!["h".into()],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        });
    });
}

#[gpui::test]
async fn ambiguous_headers_preserve_explicit_language_choices(cx: &mut TestAppContext) {
    let (fs, project, _) = setup(cx).await;
    register_objc_headers(&project, cx);
    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store
                .set_user_settings(r#"{"file_types":{"Objective-C":["pinned.h"]}}"#, cx)
                .unwrap()
        })
    });
    fs.insert_tree(
        "/symbols",
        json!({
            "pinned.h": "struct Pinned {};",
            "default.h": "struct DefaultHeader {};",
            "marked.h": "// -*- mode: Objective-C; -*-\nstruct Marked {};",
            "cpp.h": "// -*- mode: C++; -*-\nstruct CppHeader {};"
        }),
    )
    .await;
    cx.run_until_parked();
    let disk = scheduled_prebuild(&project, cx).await.unwrap();
    for (file, included) in [
        ("default.h", true),
        ("pinned.h", false),
        ("marked.h", false),
        ("cpp.h", true),
    ] {
        assert_eq!(
            disk.entries
                .iter()
                .any(|(path, _)| path.path.as_unix_str() == file),
            included,
            "{file}"
        );
    }
}

#[gpui::test]
async fn syntax_index_bvss_keeps_unsaved_header_in_query_view(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    register_objc_headers(&project, cx);
    fs.insert_file("/symbols/edit.h", b"struct Editable {};".to_vec())
        .await;
    let header = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/symbols/edit.h", cx)
        })
        .await
        .unwrap();
    header.update(cx, |header, cx| {
        assert_eq!(header.language().unwrap().name().as_ref(), "Objective-C");
        header.set_text("struct Editable { int edit_only(); };", cx)
    });
    let source = "/*😀*/ int use(Editable* widget) { return widget->edit_only(); }";
    buffer.update(cx, |buffer, cx| buffer.set_text(source, cx));
    let offset = source.find("edit_only").unwrap();
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let prepared = store
        .update(cx, |store, cx| {
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, cx)
        })
        .await
        .unwrap();
    let query = prepared.bellevue.as_ref().expect("BVSS query available");
    let caret = u32::try_from(prepared.source_snapshot.offset_to_offset_utf16(offset).0).unwrap();
    let targets = query
        .targets(caret, true, &bvss::CancelHandle::new())
        .unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].3, "edit_only".len() as u32);
    let refs = query.references(caret).unwrap();
    assert!(refs.iter().any(
        |(doc, _, ranges)| Some(doc) == prepared.source_path.as_ref()
            && ranges.contains(&(caret, "edit_only".len() as u32))
    ));
    let candidates = query.completions(&prepared.source_snapshot, caret + 4);
    assert!(candidates.iter().any(|item| {
        item.new_text == "edit_only"
            && item
                .replace_range
                .start
                .to_offset(&prepared.source_snapshot)
                == offset
    }));
    let links = store
        .update(cx, |store, cx| {
            store.local_syntax_definitions(
                &buffer,
                offset,
                true,
                SymbolQuerySource::Buffer,
                SymbolQueryTrace::new("declaration"),
                cx,
            )
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].target.buffer, header);
}

#[cfg(unix)]
#[gpui::test]
async fn syntax_index_reopens_persisted_project(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let main = root.join("main.cpp");
    let target = root.join("target.cpp");
    let source = "void call() { old_target(); new_target(); }";
    std::fs::write(&main, source).unwrap();
    std::fs::write(&target, "void old_target() {}").unwrap();
    std::fs::write(root.join("deleted.cpp"), "void removed() {}").unwrap();
    std::fs::write(root.join("before.cpp"), "void renamed() {}").unwrap();
    let manifest = bellevue::cache_path(&root, "files.sqlite");
    for stage in [
        "cold",
        "unchanged",
        "legacy",
        "corrupt",
        "missing_database",
        "settings",
        "changed",
    ] {
        match stage {
            "settings" => cx.update(|cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_user_settings(r#"{"modeline_lines":0}"#, cx)
                        .unwrap();
                })
            }),
            "legacy" => std::fs::remove_file(&manifest).unwrap(),
            "corrupt" => std::fs::write(&manifest, b"broken manifest").unwrap(),
            "missing_database" => {
                std::fs::remove_file(bellevue::cache_path(&root, "cpp.sqlite")).unwrap()
            }
            _ => {}
        }
        if stage == "changed" {
            let mtime = target.metadata().unwrap().modified().unwrap();
            std::fs::write(&target, "void new_target() {}").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&target)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            std::fs::remove_file(root.join("deleted.cpp")).unwrap();
            std::fs::rename(root.join("before.cpp"), root.join("after.cpp")).unwrap();
            std::fs::write(root.join("added.cpp"), "void added() {}").unwrap();
        }
        let project = Project::test(fs::RealFs::new(cx.executor()), [root.as_path()], cx).await;
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        set_tree_sitter(&project, true, cx);
        project.read_with(cx, |project, _| project.languages().add(cpp_language()));
        let disk = scheduled_prebuild(&project, cx).await.unwrap();
        assert_eq!(disk.warning, None);
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&main, cx))
            .await
            .unwrap();
        let name = if stage == "changed" {
            "new_target"
        } else {
            "old_target"
        };
        let result = project
            .update(cx, |project, cx| {
                project.definitions(&buffer, source.find(name).unwrap(), cx)
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.len(), 1);
        if stage == "changed" {
            let stale = project
                .update(cx, |project, cx| {
                    project.definitions(&buffer, source.find("old_target").unwrap(), cx)
                })
                .await
                .unwrap();
            assert!(stale.is_none_or(|links| links.is_empty()));
        }
        let names: Vec<_> = disk
            .entries
            .iter()
            .map(|(path, _)| path.path.as_unix_str())
            .collect();
        assert_eq!(names.contains(&"deleted.cpp"), stage != "changed");
        assert_eq!(names.contains(&"before.cpp"), stage != "changed");
        assert_eq!(names.contains(&"after.cpp"), stage == "changed");
        assert_eq!(names.contains(&"added.cpp"), stage == "changed");
        let expected = match stage {
            "cold" | "legacy" | "corrupt" | "missing_database" | "settings" => 4,
            "unchanged" => 0,
            _ => 3,
        };
        assert_eq!(disk.source_reads, expected);
        let weak = Arc::downgrade(&disk);
        drop((result, buffer, disk, project));
        cx.update(|_| {});
        cx.run_until_parked();
        assert!(
            weak.upgrade().is_none(),
            "closed project retained its disk snapshot"
        );
        for family in ["cpp", "js"] {
            let lock = std::fs::OpenOptions::new()
                .write(true)
                .open(bellevue::cache_path(&root, &format!("{family}.lock")))
                .unwrap();
            lock.try_lock()
                .expect("closed project retained its BVSS writer");
        }
    }
    // The fixture uses the real index directory. Remove only this project's cache.
    for suffix in [
        "cpp.sqlite",
        "js.sqlite",
        "cpp.lock",
        "js.lock",
        "files.sqlite",
    ] {
        std::fs::remove_file(bellevue::cache_path(&root, suffix)).unwrap();
    }
}

#[gpui::test]
async fn syntax_index_close_cancels_waiting_build_and_query(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let store = project.read_with(cx, |project, _| project.lsp_store());
    let lock = store.read_with(cx, |store, _| store.syntax_index_build_lock_for_test());
    let guard = lock.lock().await;
    set_tree_sitter(&project, false, cx);
    set_tree_sitter(&project, true, cx);
    let pending = scheduled_prebuild(&project, cx);
    let query = project.update(cx, |project, cx| {
        let offset = buffer.read(cx).text().find("reset").unwrap();
        project.declarations(&buffer, offset, cx)
    });
    cx.run_until_parked();
    drop((query, buffer, project, store));
    cx.update(|_| {});
    cx.run_until_parked();
    drop(guard);
    assert!(pending.await.is_err());
}

#[gpui::test]
async fn syntax_index_progress_counts_actual_writes_across_language_families(
    cx: &mut TestAppContext,
) {
    let (fs, project, _) = setup(cx).await;
    let trees = project.read_with(cx, |project, cx| {
        project.lsp_store().read(cx).symbol_worktrees(cx)
    });
    let writers = bellevue::Writers::open(&trees[0].0.abs_path(), true, None).unwrap();
    let mut entries = sum_tree::TreeMap::default();
    let mut sources = HashMap::default();
    let mut previous = None;
    let large_cpp: String = (0..20_000)
        .map(|i| format!("int indexed_{i}() {{ return {i}; }}\n"))
        .collect();
    for (name, kind, text) in [
        ("a.cpp", SymbolLanguage::Cpp, large_cpp.as_str()),
        ("b.js", SymbolLanguage::JavaScript, "function b() {}"),
    ] {
        let digest = Sha256::digest(text.as_bytes()).into();
        let path = ProjectPath {
            worktree_id: trees[0].0.id(),
            path: rel_path(name).into(),
        };
        sources.insert((trees[0].0.abs_path().join(name), digest), Arc::from(text));
        entries.insert(
            path,
            DiskIndexEntry {
                stamp: None,
                kind,
                digest,
            },
        );
    }
    for round in ["cold", "cached", "deleted", "failed"] {
        if round == "deleted" {
            entries.remove(&ProjectPath {
                worktree_id: trees[0].0.id(),
                path: rel_path("a.cpp").into(),
            });
        }
        if round == "failed" {
            sources.clear();
            entries.insert(
                ProjectPath {
                    worktree_id: trees[0].0.id(),
                    path: rel_path("missing.cpp").into(),
                },
                DiskIndexEntry {
                    stamp: None,
                    kind: SymbolLanguage::Cpp,
                    digest: [0; 32],
                },
            );
        }
        let mut updates = Vec::new();
        let result = bellevue::Generation::reconcile(
            &writers,
            &trees,
            &entries,
            previous.as_ref(),
            None,
            &sources,
            fs.as_ref(),
            &HashMap::default(),
            &AtomicBool::new(false),
            |event| updates.push((event.processed, event.total.unwrap(), event.status.unwrap())),
        )
        .await;
        let counts: Vec<_> = updates
            .iter()
            .map(|(done, total, _)| (*done, *total))
            .collect();
        match round {
            "cold" => {
                let mut expected = Vec::new();
                for (done, path) in [(0, "a.cpp"), (1, "b.js")] {
                    for action in [
                        "Reading",
                        "Preparing source for",
                        "Parsing",
                        "Extracting symbols from",
                        "Encoding index for",
                        "Writing index for",
                    ] {
                        expected.push((done, 2, format!("{action} {path}")));
                    }
                }
                expected.push((2, 2, "Finishing BVSS index".into()));
                assert_eq!(updates, expected);
            }
            "cached" => assert!(updates.is_empty()),
            "deleted" => {
                assert_eq!(counts, [(0, 1), (1, 1)]);
                assert!(updates[0].2.starts_with("Removing "));
            }
            "failed" => {
                assert_eq!(counts, [(0, 1)]);
                assert!(result.is_err());
                break;
            }
            _ => unreachable!(),
        }
        previous = result.unwrap();
    }
}
