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
                path_suffixes: vec!["cpp".into(), "hpp".into()],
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
        project.update(cx, |project, cx| project.definitions(&buffer, offset, cx))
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
            .keys()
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
            .keys()
            .any(|file| file.path.as_unix_str() == "texture.hpp")
    );
}

#[gpui::test]
async fn syntax_index_rejects_invalid_positions_without_building_a_query(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    fs.insert_file(
        std::path::Path::new("/symbols/other.hpp"),
        "struct Other {};".into(),
    )
    .await;
    cx.run_until_parked();
    project.read_with(cx, |project, cx| {
        assert!(
            project
                .lsp_store
                .read(cx)
                .symbol_index
                .cache
                .lock()
                .entries
                .is_empty()
        );
    });
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().find("comment").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_none()
    );
    project.read_with(cx, |project, cx| {
        let store = &project.lsp_store.read(cx).symbol_index;
        assert!(store.jobs.lock().pending.is_empty());
        assert_eq!(store.cache.lock().entries.len(), 1);
    });
    let include = "#include HEADER\nvoid call() {}";
    buffer.update(cx, |buffer, cx| buffer.set_text(include, cx));
    cx.run_until_parked();
    let operand = include.find("HEADER").unwrap() + 2;
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    assert!(!snapshot.is_symbol_identifier(operand));
    assert!(
        project
            .update(cx, |p, cx| p.definitions(&buffer, operand, cx))
            .await
            .unwrap()
            .is_none()
    );
    project.read_with(cx, |p, cx| {
        assert!(
            p.lsp_store
                .read(cx)
                .symbol_index
                .jobs
                .lock()
                .pending
                .is_empty()
        )
    });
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
                    None,
                    Some(SymbolQueryTrace::new("definition")),
                    cx,
                ),
                store.prepare_symbol_index(
                    &buffer,
                    project_path(&buffer, cx),
                    None,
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
    assert_eq!(first.files.len(), 2);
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
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, None, cx)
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
        assert_eq!(current.entries.len(), previous.entries.len());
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
                    store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, None, cx);
                (query, *store.symbol_index.progress_build.lock())
            })
        }));
        cx.run_until_parked();
    }
    assert!(queries.windows(2).all(|pair| pair[0].1 == pair[1].1));
    drop(guard);
    for (query, _) in queries {
        let index = query.await.unwrap();
        let paths: Vec<_> = index
            .disk
            .entries
            .keys()
            .map(|path| path.path.as_unix_str())
            .collect();
        assert!(paths.contains(&"new.cpp"));
        assert!(!paths.contains(&"old.cpp"));
        assert!(!paths.contains(&"widget.hpp"));
        let (path, entry) = index
            .disk
            .entries
            .iter()
            .find(|(path, _)| path.path.as_unix_str() == "new.cpp")
            .unwrap();
        assert_eq!(
            entry
                .document
                .as_ref()
                .unwrap()
                .load(path)
                .unwrap()
                .text
                .as_ref(),
            "void latest() {}"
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
    let current = &warm.entries[path];
    assert_eq!(
        (current.modified, current.inode, current.size),
        (entry.modified, entry.inode, entry.size)
    );
    assert_eq!(
        current
            .document
            .as_ref()
            .unwrap()
            .load(path)
            .unwrap()
            .text
            .as_ref(),
        updated
    );
}

#[test]
fn syntax_index_buffer_cache_evicts_least_recently_used_document() {
    let language = cpp_language();
    let document = index_text("struct Widget { void reset(); };", &language, None).unwrap();
    let path = |name| ProjectPath {
        worktree_id: worktree::WorktreeId::from_usize(1),
        path: rel_path(name).into(),
    };
    let cost = document.memory_cost();
    let mut cache = DocumentCache {
        budget: cost * 2,
        ..Default::default()
    };
    cache.insert(path("one.hpp"), "one".into(), document.clone());
    cache.insert(path("two.hpp"), "two".into(), document.clone());
    for name in ["one.hpp", "two.hpp"] {
        cache.entries.get_mut(&path(name)).unwrap().accessed_at -= Duration::from_secs(1);
    }
    assert!(cache.get(&path("one.hpp"), "one").is_some());
    cache.insert(path("hot.cpp"), "hot".into(), document);
    assert_eq!(cache.bytes, cost * 2);
    assert!(cache.get(&path("one.hpp"), "one").is_some());
    assert!(cache.get(&path("two.hpp"), "two").is_none());
    assert_eq!(cache.entries.len(), 2);
    assert_eq!(cache.evictions, 1);
    assert!(cache.get(&path("hot.cpp"), "hot").is_some());
    assert!(cache.get(&path("hot.cpp"), "changed").is_none());
    assert_eq!(cache.bytes, cost);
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
        assert!(store.symbol_index.cache.lock().entries.is_empty());
    });
}

#[gpui::test]
async fn syntax_index_reuses_disk_documents_and_refreshes_changed_files(cx: &mut TestAppContext) {
    let (fs, project, buffer) = setup(cx).await;
    let query = |cx: &mut TestAppContext| {
        project.update(cx, |project, cx| {
            let offset = buffer.read(cx).text().find("reset").unwrap();
            project.definitions(&buffer, offset, cx)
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
        assert!(lines.iter().any(|line| line == "Indexed symbols/main.cpp"));
        assert!(
            lines
                .iter()
                .any(|line| line == "Indexed symbols/widget.hpp")
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("0 disk reused, 0 memory reused, 2 indexed"))
        );
        assert_eq!(store.syntax_index_progress(), None);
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
        assert!(!lines.iter().any(|line| line == "Indexed symbols/main.cpp"));
        assert!(
            lines
                .iter()
                .any(|line| line == "Indexed symbols/widget.hpp")
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("0 disk reused, 1 memory reused, 1 indexed"))
        );
    });
    assert!(!Arc::ptr_eq(&first, &next));
    let before = first
        .entries
        .iter()
        .find(|(path, _)| path.path.as_unix_str() == "main.cpp")
        .unwrap();
    let after = next.entries.get(before.0).unwrap();
    assert!(Arc::ptr_eq(
        &before.1.document.as_ref().unwrap().load(before.0).unwrap(),
        &after.document.as_ref().unwrap().load(before.0).unwrap()
    ));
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
async fn syntax_index_retries_files_after_a_failed_read(cx: &mut TestAppContext) {
    let (fs, project, _) = setup(cx).await;
    let header = std::path::Path::new("/symbols/marked.data");
    let source = b"// -*- mode: C++; -*-\nstruct Marked {};";
    fs.insert_file(header, source.to_vec()).await;
    cx.run_until_parked();
    let (languages, worktrees) = project.read_with(cx, |project, cx| {
        let worktrees: Vec<_> = project
            .worktree_store()
            .read(cx)
            .worktrees()
            .map(|worktree| {
                let worktree = worktree.read(cx);
                (worktree.snapshot(), worktree.full_path(RelPath::empty()))
            })
            .collect();
        (project.languages().clone(), worktrees)
    });
    let generation = DiskGeneration {
        worktree: 0,
        settings: 0,
        languages: languages.language_configuration_version(),
    };
    let worktree_ids: Vec<_> = worktrees
        .iter()
        .map(|(worktree, _)| worktree.id())
        .collect();
    let settings = cx.update(|cx| DiskLanguageSettings::new(cx, &worktree_ids));
    let mut disk = build_disk_index(
        fs.as_ref(),
        &languages,
        &settings,
        &worktrees,
        None,
        generation,
        None,
        &mut IndexProgress::new(async_channel::unbounded().0),
        &AtomicBool::new(false),
        &HashSet::default(),
        &HashMap::default(),
    )
    .await
    .unwrap();
    let path = ProjectPath {
        worktree_id: worktree_ids[0],
        path: rel_path("marked.data").into(),
    };
    let entry = disk.entries.get_mut(&path).unwrap();
    assert_eq!(
        entry.document.as_ref().unwrap().language(),
        SymbolLanguage::Cpp
    );
    entry.modified = None;
    fs::Fs::remove_file(fs.as_ref(), header, fs::RemoveOptions::default())
        .await
        .unwrap();

    let (progress_tx, progress_rx) = async_channel::unbounded();
    for _ in 0..2 {
        disk = build_disk_index(
            fs.as_ref(),
            &languages,
            &settings,
            &worktrees,
            Some(&disk),
            generation,
            None,
            &mut IndexProgress::new(progress_tx.clone()),
            &AtomicBool::new(false),
            &HashSet::default(),
            &HashMap::default(),
        )
        .await
        .unwrap();
        assert!(disk.retry_after.is_some());
        assert_eq!(disk.failed_files.get(&path), Some(&SymbolLanguage::Cpp));
        assert!(!disk.entries.contains_key(&path));
    }

    fs.insert_file(header, source.to_vec()).await;
    let recovered = build_disk_index(
        fs.as_ref(),
        &languages,
        &settings,
        &worktrees,
        Some(&disk),
        generation,
        None,
        &mut IndexProgress::new(progress_tx.clone()),
        &AtomicBool::new(false),
        &HashSet::default(),
        &HashMap::default(),
    )
    .await
    .unwrap();
    assert!(recovered.retry_after.is_none());
    assert!(recovered.failed_files.is_empty());
    assert!(recovered.entries.get(&path).unwrap().document.is_some());
    let logs: Vec<_> = std::iter::from_fn(|| progress_rx.try_recv().ok())
        .flat_map(|update| update.log_lines)
        .collect();
    assert!(
        logs.iter()
            .any(|line| line.starts_with("Failed symbols/marked.data:"))
    );
    assert!(
        logs.iter()
            .any(|line| line == "Indexed symbols/marked.data")
    );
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
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, None, cx)
        })
        .await
        .unwrap();
    let header_document = prepared
        .files
        .iter()
        .find(|file| {
            file.path
                .as_ref()
                .is_some_and(|path| path.path.as_unix_str() == "widget.hpp")
        })
        .unwrap();
    store.read_with(cx, |store, _| {
        let mut jobs = store.symbol_index.jobs.lock();
        let disk = jobs.disk.as_ref().unwrap();
        let cached = disk
            .entries
            .get(header_document.path.as_ref().unwrap())
            .unwrap();
        assert!(Arc::ptr_eq(
            &cached
                .document
                .as_ref()
                .unwrap()
                .load(header_document.path.as_ref().unwrap())
                .unwrap(),
            &header_document
                .document
                .load(header_document.path.as_ref())
                .unwrap()
        ));
        jobs.disk = Some(Arc::new(DiskIndex {
            bellevue: None,
            generation: disk.generation,
            entries: disk.entries.clone(),
            archives: HashMap::default(),
            retry_after: None,
            failed_files: [(header_document.path.clone().unwrap(), SymbolLanguage::Cpp)]
                .into_iter()
                .collect(),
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
    let local = definitions("local", cx).await.unwrap().unwrap();
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].target.buffer, buffer);
    drop(header);
}

#[gpui::test]
async fn syntax_index_survives_lazy_load_and_caches_unavailable_grammars(cx: &mut TestAppContext) {
    let (_, project, buffer) = setup(cx).await;
    let languages = project.read_with(cx, |project, _| project.languages().clone());
    languages.register_test_language(LanguageConfig {
        name: "Java".into(),
        ..Default::default()
    });
    let loader_ready = Arc::new(AtomicBool::new(false));
    let kotlin = LanguageConfig {
        name: "Kotlin".into(),
        grammar: Some("test-grammar".into()),
        ..Default::default()
    };
    languages.register_native_grammars([("test-grammar", tree_sitter_cpp::LANGUAGE)]);
    languages.register_language(
        kotlin.name.clone(),
        kotlin.grammar.clone(),
        kotlin.matcher.clone(),
        false,
        None,
        Arc::new({
            let loader_ready = loader_ready.clone();
            move || {
                let config = kotlin.clone();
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
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, None, cx)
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
    assert!(first_disk.failed_grammars.contains(&SymbolLanguage::Kotlin));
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
            .language_for_name("Kotlin")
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
        store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, None, cx)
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

    let watch_calls = fs.watch_calls();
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
            .keys()
            .any(|path| { path.path.as_ref() == rel_path("deep/generated/widget.hpp") })
    );
    assert_eq!(fs.watch_calls(), watch_calls);
    assert_eq!(
        fs.watched_paths()
            .iter()
            .filter(|path| path.as_path() == std::path::Path::new("/symbols"))
            .count(),
        1
    );

    let rescanned_deep_directory = Arc::new(AtomicBool::new(false));
    fs.before_read_dir("/symbols/deep/generated", {
        let rescanned_deep_directory = rescanned_deep_directory.clone();
        async move { rescanned_deep_directory.store(true, Ordering::Relaxed) }.boxed()
    });
    fs.simulate_watcher_overflow("/symbols");
    let refreshed = scheduled_prebuild(&project, cx).await.unwrap();
    assert!(!rescanned_deep_directory.load(Ordering::Relaxed));
    assert!(
        refreshed
            .entries
            .keys()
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

#[test]
fn syntax_index_archives_more_than_sixty_four_mib_and_repairs_corruption() {
    let project = tempfile::tempdir().unwrap();
    let archive = ArchiveDirectory::open(project.path()).unwrap();
    let guard = archive.lock().unwrap();
    archive.reuse_or_collect(None).unwrap();
    let language = cpp_language();
    let mut manifest = Manifest::new("test".to_owned());
    let padding = " ".repeat(2 * 1024 * 1024 + 1);
    let mut path = String::new();
    for index in 0..33 {
        path = format!("deep/nested/source_{index}.cpp");
        let source = format!("{padding}void archived_{index}() {{}}");
        let document = index_text(&source, &language, None).unwrap();
        let record = archive.store_document(&document).unwrap();
        manifest.files.insert(
            path.clone(),
            FileRecord {
                stamp: FileStamp::from_metadata(
                    fs::MTime::from_seconds_and_nanos(1, 0),
                    source.len() as u64,
                    index,
                )
                .unwrap(),
                document: Some(record),
            },
        );
    }
    archive.store_manifest(manifest, None).unwrap();
    drop((guard, archive));

    let archive = ArchiveDirectory::open(project.path()).unwrap();
    let _guard = archive.lock().unwrap();
    let manifest = archive.manifest().unwrap();
    archive.reuse_or_collect(Some(&manifest)).unwrap();
    assert_eq!(manifest.files.len(), 33);
    assert_eq!(
        archive
            .postings(&manifest, "archived_32", false, false)
            .unwrap(),
        [path.clone()]
    );
    assert_eq!(
        archive
            .postings(&manifest, "archived_3", true, false)
            .unwrap()
            .len(),
        4
    );
    let record = manifest.files[&path].document.as_ref().unwrap();
    let loaded = archive.document(record, Some(path.clone())).unwrap();
    assert!(loaded.symbols[0].range.start > 2 * 1024 * 1024);
    assert!(project.path().join(".tree-sitter/.gitignore").is_file());

    archive.corrupt_for_test(record).unwrap();
    assert!(archive.document(record, None).is_err());
    assert!(archive.needs_repair());
    assert!(!archive.contains_document(record));
    archive.store_document(&loaded).unwrap();
    let manifest = archive
        .store_manifest(manifest.clone(), Some(&manifest))
        .unwrap();
    assert!(
        archive
            .document(manifest.files[&path].document.as_ref().unwrap(), None)
            .is_ok()
    );
    assert!(!archive.needs_repair());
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
    assert!(store.read_with(cx, |store, _| store.syntax_index_progress().is_some()));

    set_tree_sitter(&project, false, cx);
    assert!(store.read_with(cx, |store, _| store.syntax_index_progress().is_none()));
    assert!(store.read_with(cx, |store, _| store.symbol_index.scans.lock().is_empty()));
    assert!(!project.read_with(cx, |project, cx| {
        project.supports_syntax_symbols(&buffer, cx)
    }));
    let offset = buffer.read_with(cx, |buffer, _| buffer.text().find("reset").unwrap());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
            .await
            .unwrap()
            .is_none_or(|locations| locations.is_empty())
    );
    assert!(pending.await.is_err());
    drop(guard);

    set_tree_sitter(&project, true, cx);
    assert!(scheduled_prebuild(&project, cx).await.is_ok());
    assert!(
        project
            .update(cx, |project, cx| project.definitions(&buffer, offset, cx))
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
    assert!(prepared.files.iter().all(|file| {
        file.path
            .as_ref()
            .is_none_or(|path| path.worktree_id == parent_id)
    }));
    assert!(
        prepared
            .disk
            .entries
            .keys()
            .all(|path| path.worktree_id == parent_id)
    );
    drop(prepared);

    set_tree_sitter(&project, false, cx);
    assert!(!project.read_with(cx, |project, cx| {
        project.supports_syntax_symbols(&parent_buffer, cx)
    }));
}

#[gpui::test]
async fn syntax_index_bvss_queries_skip_legacy_extraction_after_disk_prebuild(
    cx: &mut TestAppContext,
) {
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
    let archive = ArchiveDirectory::open(&root).unwrap();
    let writer = archive.lock().unwrap();
    let mut prebuild = scheduled_prebuild(&project, cx);
    assert!(futures::poll!(&mut prebuild).is_pending());
    assert!(cx.spawn(|_| async { true }).await);
    drop(writer);
    drop(archive);
    let cold = prebuild.await.unwrap();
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
    assert!(
        root.join(".tree-sitter/zed-symbols/manifest.rkyv")
            .is_file()
    );
    let check_parses = |after_miss: bool, cx: &TestAppContext| {
        project.read_with(cx, |project, cx| {
            let store = project.lsp_store.read(cx);
            let jobs = store.symbol_index.jobs.lock();
            let disk = jobs.disk.as_ref().unwrap();
            let mut count = 0;
            for (path, entry) in &disk.entries {
                let Some(DiskDocument::Source(doc)) = &entry.document else {
                    continue;
                };
                assert!(matches!(doc.source, DeferredSource::Archived(..)));
                if after_miss && path.path.as_unix_str() == "main.cpp" {
                    assert!(doc.parses.load(Ordering::Relaxed) > 0);
                } else {
                    assert_eq!(doc.parses.load(Ordering::Relaxed), 0, "{path:?}");
                }
                assert!(doc.fallback.lock().upgrade().is_none(), "{path:?}");
                count += 1;
            }
            assert_eq!(count, 35);
        });
    };
    check_parses(false, cx);
    let miss = source.find("i();").unwrap();
    let result = project
        .update(cx, |project, cx| project.definitions(&buffer, miss, cx))
        .await
        .unwrap();
    assert!(result.is_none_or(|targets| targets.is_empty()));
    check_parses(true, cx);
    let cold_reads_for_refresh = cold.source_reads;
    drop((definitions, references, buffer, project, cold));
    cx.run_until_parked();

    let reopened = Project::test(fs::RealFs::new(cx.executor()), [root.as_path()], cx).await;
    reopened.read_with(cx, |project, _| project.languages().add(cpp_language()));
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    reopened.read_with(cx, |project, cx| {
        let store = project.lsp_store.read(cx);
        assert!(store.symbol_index.disk_build.lock().is_none());
        assert!(store.symbol_index.scans.lock().is_empty());
    });

    set_tree_sitter(&reopened, true, cx);
    let warm = scheduled_prebuild(&reopened, cx).await.unwrap();
    assert_eq!(warm.source_reads, 0);
    assert!(!warm.archives.is_empty());
    cx.run_until_parked();
    reopened.read_with(cx, |project, cx| {
        let store = project.lsp_store.read(cx);
        let (_, truncated, lines) = store.syntax_index_log_since(0);
        assert!(!truncated);
        assert!(!lines.iter().any(|line| line.starts_with("Indexed ")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("35 disk reused, 0 memory reused, 0 indexed"))
        );
        assert_eq!(store.syntax_index_progress(), None);
    });

    let refresh = |full, cx: &mut TestAppContext| {
        reopened.update(cx, |project, cx| {
            let id = project.visible_worktrees(cx).next().unwrap().read(cx).id();
            project
                .lsp_store()
                .update(cx, |store, cx| store.refresh_symbol_worktree(id, full, cx));
        });
        scheduled_prebuild(&reopened, cx)
    };
    std::fs::write(root.join("new.hpp"), "struct NewlyAdded {};").unwrap();
    let incremental = refresh(false, cx).await.unwrap();
    assert!(
        incremental
            .entries
            .keys()
            .any(|path| path.path.as_unix_str() == "new.hpp")
    );
    assert!(incremental.source_reads < cold_reads_for_refresh);
    let rebuilt = refresh(true, cx).await.unwrap();
    assert!(rebuilt.source_reads >= cold_reads_for_refresh);
    assert_eq!(rebuilt.entries.len(), incremental.entries.len());

    drop((warm, incremental, rebuilt, reopened));
    cx.run_until_parked();
    let archive = ArchiveDirectory::open(&root).unwrap();
    let guard = archive.lock().unwrap();
    let mut manifest = archive.manifest().unwrap();
    let record = manifest
        .files
        .get_mut("zz_target.cpp")
        .unwrap()
        .document
        .as_mut()
        .unwrap();
    record.text_digest[0] ^= 1;
    assert!(!archive.contains_document(record));
    archive.store_manifest(manifest, None).unwrap();
    drop((guard, archive));

    let repaired = Project::test(fs::RealFs::new(cx.executor()), [root.as_path()], cx).await;
    repaired.read_with(cx, |project, _| project.languages().add(cpp_language()));
    set_tree_sitter(&repaired, true, cx);
    let recovered = scheduled_prebuild(&repaired, cx).await.unwrap();
    assert_eq!(recovered.source_reads, 1);
    let archive = ArchiveDirectory::open(&root).unwrap();
    let manifest = archive.manifest().unwrap();
    assert!(archive.contains_document(manifest.files["zz_target.cpp"].document.as_ref().unwrap()));
    // A damaged spelling can still be structurally valid UTF-8 in a valid rkyv record.
    let manifest_path = root.join(".tree-sitter/zed-symbols/manifest.rkyv");
    let mut bytes = std::fs::read(&manifest_path).unwrap();
    let word = b"archived_target";
    let at = bytes.windows(word.len()).position(|s| s == word).unwrap();
    bytes[at] = b'z';
    std::fs::write(manifest_path, bytes).unwrap();
    assert!(archive.manifest().is_err());
}

#[test]
fn syntax_index_keeps_previous_generations_readable_while_in_use() {
    let project = tempfile::tempdir().unwrap();
    let language = cpp_language();
    let original = ArchiveDirectory::open(project.path()).unwrap();
    let writer = original.lock().unwrap();
    original.reuse_or_collect(None).unwrap();
    let mut manifest = Manifest::new("test".to_owned());
    let document = index_text("void original_symbol() {}", &language, None).unwrap();
    let record = original.store_document(&document).unwrap();
    let stamp = FileStamp::from_metadata(fs::MTime::from_seconds_and_nanos(1, 0), 1, 1).unwrap();
    manifest.files.insert(
        "first.cpp".to_owned(),
        FileRecord {
            stamp,
            document: Some(record.clone()),
        },
    );
    let first = original.store_manifest(manifest, None).unwrap();
    drop(writer);

    let updated = ArchiveDirectory::open(project.path()).unwrap();
    let writer = updated.lock().unwrap();
    updated.reuse_or_collect(Some(&first)).unwrap();
    let second = updated
        .store_manifest(Manifest::new("test".to_owned()), Some(&first))
        .unwrap();
    drop(writer);
    assert!(
        updated
            .postings(&second, "original_symbol", false, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        original
            .postings(&first, "original_symbol", false, false)
            .unwrap(),
        ["first.cpp"]
    );
    assert!(original.document(&record, None).is_ok());
    drop((updated, original));

    let reloaded = ArchiveDirectory::open(project.path()).unwrap();
    let _writer = reloaded.lock().unwrap();
    let manifest = reloaded.manifest().unwrap();
    reloaded.reuse_or_collect(Some(&manifest)).unwrap();
    assert!(!reloaded.contains_document(&record));
}

#[test]
fn syntax_index_falls_back_when_project_storage_is_unavailable() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join(".tree-sitter"), "existing file").unwrap();
    let archive = ArchiveDirectory::open(project.path()).unwrap();
    let path = archive.path_for_test().to_owned();
    assert!(path.starts_with(paths::temp_dir()));
    let writer = archive.lock().unwrap();
    archive.reuse_or_collect(None).unwrap();
    archive
        .store_manifest(Manifest::new("test".to_owned()), None)
        .unwrap();
    assert!(path.join("manifest.rkyv").is_file());
    drop((writer, archive));
    std::fs::remove_dir_all(path).unwrap();
    assert_eq!(
        std::fs::read_to_string(project.path().join(".tree-sitter")).unwrap(),
        "existing file"
    );
}

#[gpui::test]
async fn syntax_index_bvss_keeps_unsaved_header_in_query_view(cx: &mut TestAppContext) {
    let (_fs, project, buffer) = setup(cx).await;
    let header = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/symbols/widget.hpp", cx)
        })
        .await
        .unwrap();
    header.update(cx, |header, cx| {
        header.set_text("struct Widget { int edit_only(); };", cx)
    });
    let source = "/*😀*/ int use(Widget* widget) { return widget->edit_only(); }";
    buffer.update(cx, |buffer, cx| buffer.set_text(source, cx));
    let offset = source.find("edit_only").unwrap();
    let store = project.read_with(cx, |project, _| project.lsp_store.clone());
    let prepared = store
        .update(cx, |store, cx| {
            store.prepare_symbol_index(&buffer, project_path(&buffer, cx), None, None, cx)
        })
        .await
        .unwrap();
    let query = prepared.bellevue.as_ref().expect("BVSS query available");
    let caret = u32::try_from(prepared.source_snapshot.offset_to_offset_utf16(offset).0).unwrap();
    let targets = query
        .targets(&prepared, caret, true, &bvss::CancelHandle::new())
        .unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(&targets[0].2[targets[0].1.clone()], "edit_only");
    let refs = query.references(&prepared, caret).unwrap();
    assert!(refs.iter().any(|(doc, ranges, _)| *doc == prepared.source
        && ranges.contains(&(offset..offset + "edit_only".len()))));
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
