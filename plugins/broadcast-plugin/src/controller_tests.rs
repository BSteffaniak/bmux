use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observer_failure_survives_unregister_without_affecting_other_sources() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        let other = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        controller.source(owner, &other, true).unwrap();
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(id.clone());
            state.local = "running";
        }
        controller
            .unregister_with_error(owner, &other, Some("observer_closed"))
            .unwrap();
        assert_eq!(controller.status().unwrap().local, "running");
        assert_eq!(controller.status().unwrap().error_code, None);
        controller
            .unregister_with_error(owner, &id, Some("observer_timeout"))
            .unwrap();
        let status = controller.status().unwrap();
        assert_eq!(status.local, "unavailable");
        assert_eq!(status.error_code.as_deref(), Some("observer_timeout"));
        assert!(controller.sources().unwrap().is_empty());
        controller.shutdown().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_observer_does_not_overwrite_stopped_status() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        controller.state.lock().unwrap().selected = Some(id.clone());
        controller
            .unregister_with_error(owner, &id, Some("observer_closed"))
            .unwrap();
        assert_eq!(controller.status().unwrap().local, "stopped");
        assert_eq!(controller.status().unwrap().error_code, None);
        controller.shutdown().await;
    })
    .await;
}

pub(super) fn frame(generation: &str, revision: u64) -> Vec<u8> {
    let scene =
        bmux_tui::presentation::PresentationState::new(bmux_tui::geometry::Rect::new(0, 0, 2, 1));
    let prepared = scene
        .prepare(bmux_tui::damage::Damage::Full, |_| {})
        .unwrap();
    let frame = bmux_web_renderer::BrowserFrame::from_prepared_in_generation(
        generation, revision, &prepared,
    )
    .unwrap();
    bmux_web_renderer::encode_binary(&frame).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_duplicates_ignore_frame_revision_but_preserve_refresh_and_generation() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(id.clone());
            state.local = "running";
        }
        let refresh = controller.source(owner, &id, false).unwrap().refresh;
        assert!(
            controller
                .publish(owner, &id, refresh, frame("scene", 1))
                .unwrap()
        );
        assert!(
            controller
                .publish(owner, &id, refresh, frame("scene", 2))
                .unwrap()
        );
        // Cross an actual delivery deadline: without a destination, the worker must
        // not dequeue and lose the sole repair. Duplicate suppression is independent
        // of how quickly the test thread inspects pending state.
        tokio::time::sleep(Duration::from_secs_f64(2.0 / 60.0)).await;
        {
            let state = controller.state.lock().unwrap();
            assert_eq!(state.suppressed, 1);
            assert_eq!(state.coalesced, 0);
            let retained =
                bmux_web_renderer::decode_binary(&state.pending.as_ref().unwrap().bytes, None)
                    .unwrap();
            assert_eq!(retained.revision(), 1);
        }
        {
            let mut state = controller.state.lock().unwrap();
            state.invalidate();
        }
        let refreshed = controller.source(owner, &id, false).unwrap().refresh;
        assert!(
            controller
                .publish(owner, &id, refreshed, frame("scene", 2))
                .unwrap()
        );
        assert!(
            !controller
                .publish(owner, &id, refreshed, frame("replacement", 1))
                .unwrap()
        );
        let replaced = controller.source(owner, &id, false).unwrap().refresh;
        assert!(replaced > refreshed);
        assert!(
            controller
                .publish(owner, &id, replaced, frame("replacement", 1))
                .unwrap()
        );
        assert_eq!(controller.delivery_counters().unwrap().suppressed, 1);
        controller.shutdown().await;
        assert_eq!(controller.delivery_counters().unwrap().suppressed, 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn content_key_preserves_interaction_and_generation_but_ignores_frame_revision() {
    crate::host_io_scope(async move {
        let bytes = frame("scene", 1);
        let frame = bmux_web_renderer::decode_binary(&bytes, None).unwrap();
        let key = content_key(&frame).unwrap();
        let mut json = serde_json::to_value(&frame).unwrap();
        json["revision"] = serde_json::json!(2);
        let newer: bmux_web_renderer::BrowserFrame = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(key, content_key(&newer).unwrap());
        json["generation"] = serde_json::json!("replacement");
        let replacement: bmux_web_renderer::BrowserFrame = serde_json::from_value(json).unwrap();
        assert_ne!(key, content_key(&replacement).unwrap());
        let mut json = serde_json::to_value(&frame).unwrap();
        json["selection_text_available"] =
            serde_json::json!(!json["selection_text_available"].as_bool().unwrap());
        let changed: bmux_web_renderer::BrowserFrame = serde_json::from_value(json).unwrap();
        assert_ne!(key, content_key(&changed).unwrap());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_lifecycle_refresh_fencing_and_shutdown() {
    crate::host_io_scope(async move {
        let mut server = super::recovery_tests::TestRelay::new(false);
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        let relay = server.relay.take().unwrap();
        assert_eq!(
            controller
                .control(Control::Start(Box::new(relay), id.clone()))
                .await
                .unwrap()
                .local,
            "running"
        );
        server.event("start");
        let refresh = controller.source(owner, &id, false).unwrap().refresh;
        assert!(
            controller
                .publish(owner, &id, refresh, frame("scene", 1))
                .unwrap()
        );
        server.event("frame");
        assert_eq!(
            controller.control(Control::Pause).await.unwrap().local,
            "paused"
        );
        server.event("pause");
        assert!(
            !controller
                .publish(owner, &id, refresh, frame("scene", 2))
                .unwrap()
        );
        assert_eq!(
            controller.control(Control::Resume).await.unwrap().local,
            "running"
        );
        server.event("pause");
        server.event("resume");
        let fresh = controller.source(owner, &id, false).unwrap().refresh;
        assert!(fresh > refresh);
        assert!(
            controller
                .publish(owner, &id, fresh, frame("scene", 1))
                .unwrap()
        );
        server.event("frame");
        assert!(
            controller
                .publish(Uuid::new_v4(), &id, fresh, frame("scene", 2))
                .is_err()
        );
        assert!(
            !controller
                .publish(owner, &id, fresh, frame("new-scene", 1))
                .unwrap()
        );
        let retarget = controller.source(owner, &id, false).unwrap().refresh;
        assert!(retarget > fresh);
        assert!(
            controller
                .publish(owner, &id, retarget, frame("new-scene", 1))
                .unwrap()
        );
        server.event("frame");
        controller.shutdown().await;
        server.event("stop");
        assert_eq!(controller.status().unwrap().local, "stopped");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_source_switch_keeps_explicit_target_and_requires_full_refresh() {
    crate::host_io_scope(async move {
        use std::sync::atomic::Ordering;
        let mut server = super::recovery_tests::TestRelay::new(false);
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        controller.source(owner, &first, true).unwrap();
        controller.source(owner, &second, true).unwrap();
        controller
            .control_owned(
                owner,
                Control::Start(Box::new(server.relay.take().unwrap()), first.clone()),
            )
            .await
            .unwrap();
        server.event("start");
        let refresh = controller.source(owner, &first, false).unwrap().refresh;
        assert!(
            controller
                .publish(owner, &first, refresh, frame("first-view", 1))
                .unwrap()
        );
        server.event("frame");
        server.fail_pause.store(true, Ordering::SeqCst);
        let failed = controller
            .control_owned(owner, Control::Source(second.clone()))
            .await
            .unwrap();
        server.event("pause");
        assert_eq!(failed.source_id.as_deref(), Some(second.as_str()));
        assert_eq!(failed.local, "unavailable");
        assert!(failed.error_code.is_some());
        assert!(
            !controller
                .publish(owner, &first, refresh, frame("first-view", 2))
                .unwrap()
        );
        assert!(!controller.source(owner, &second, false).unwrap().selected);
        assert!(controller.state.lock().unwrap().pending.is_none());
        server.fail_pause.store(false, Ordering::SeqCst);
        controller
            .control_owned(owner, Control::Resume)
            .await
            .unwrap();
        // Unavailable-source pausing may already be retrying when recovery is admitted.
        loop {
            let (event, _) = server
                .events
                .recv_timeout(bmux_test_support::wait::HANG_GUARD)
                .unwrap();
            if event == "resume" {
                break;
            }
            assert!(matches!(event.as_str(), "pause" | "heartbeat"));
        }
        let renewed = controller.source(owner, &second, false).unwrap();
        assert!(renewed.selected);
        assert!(renewed.refresh > refresh);
        assert!(
            !controller
                .publish(owner, &second, refresh, frame("second-view", 1))
                .unwrap()
        );
        assert!(
            controller
                .publish(owner, &second, renewed.refresh, frame("second-view", 1))
                .unwrap()
        );
        let bytes = server.event("frame");
        let mirrored = bmux_web_renderer::decode_binary(&bytes, None).unwrap();
        assert_eq!(mirrored.generation(), "second-view");
        controller.shutdown().await;
        server.event("stop");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lease_expiry_and_unregister_never_revive_old_authority() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        {
            let mut state = controller.state.lock().unwrap();
            state.local = "running";
            state.selected = Some(id.clone());
            state.sources.get_mut(&id).unwrap().expires = Instant::now() - Duration::from_secs(1);
        }
        assert!(controller.source(owner, &id, false).is_err());
        assert!(
            !controller
                .publish(owner, &id, 1, frame("scene", 1))
                .unwrap()
        );
        controller.unregister(owner, &id).unwrap();
        assert_eq!(controller.status().unwrap().local, "unavailable");
        assert!(controller.source(owner, &id, false).is_err());
        controller.shutdown().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_starts_existing_source_without_taking_producer_ownership() {
    crate::host_io_scope(async move {
        for profile in [false, true] {
            let mut server = super::recovery_tests::TestRelay::new(false);
            let controller = Controller::new().unwrap();
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let producer = Uuid::new_v4();
            let operator = Uuid::new_v4();
            let id = Uuid::new_v4().to_string();
            controller
                .register_label(producer, &id, "Existing source")
                .unwrap();
            let mut rejected = super::recovery_tests::TestRelay::new(false);
            assert_eq!(
                controller
                    .control_owned(
                        operator,
                        Control::Start(Box::new(rejected.relay.take().unwrap()), id.clone())
                    )
                    .await
                    .err(),
                Some("source_not_owned")
            );
            let relay = server.relay.take().unwrap();
            let status = if profile {
                controller
                    .start_profile_publication(
                        &id,
                        relay,
                        "https://example.com/live".into(),
                        root.path(),
                    )
                    .await
                    .unwrap()
                    .local
            } else {
                // The old CLI path rejects this distinct connection before admission.
                assert_eq!(
                    controller
                        .control_owned(operator, Control::Source(id.clone()))
                        .await
                        .err(),
                    Some("source_not_owned")
                );
                controller
                    .control_publication(Control::Start(Box::new(relay), id.clone()))
                    .await
                    .unwrap()
                    .local
            };
            assert_eq!(status, "running");
            server.event("start");
            assert_eq!(
                controller.state.lock().unwrap().selected_owner,
                Some(producer)
            );
            let mut replacement = super::recovery_tests::TestRelay::new(false);
            assert_eq!(
                controller
                    .start_profile_publication(
                        &id,
                        replacement.relay.take().unwrap(),
                        "other-url".into(),
                        root.path()
                    )
                    .await
                    .err(),
                Some("source_unavailable_or_already_started")
            );
            assert!(controller.state.lock().unwrap().owned.is_none());
            assert_eq!(
                controller.source(operator, &id, false).err(),
                Some("source_not_owned")
            );
            let refresh = controller.source(producer, &id, false).unwrap().refresh;
            assert!(
                controller
                    .publish(producer, &id, refresh, frame("scene", 1))
                    .unwrap()
            );
            server.event("frame");
            assert!(
                !controller
                    .stop_owned(producer, "obsolete-token")
                    .await
                    .unwrap()
            );
            assert_eq!(
                controller
                    .control_publication(Control::Stop)
                    .await
                    .unwrap()
                    .local,
                "stopped"
            );
            server.event("stop");
            if profile {
                assert_eq!(controller.turnkey_status().unwrap().viewer_url, None);
                let mut replay = super::recovery_tests::TestRelay::new(false);
                assert_eq!(
                    controller
                        .start_profile_publication(
                            &id,
                            replay.relay.take().unwrap(),
                            "url".into(),
                            root.path()
                        )
                        .await
                        .err(),
                    Some("start_identity_superseded")
                );
            }
            controller.shutdown().await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_profile_start_rejects_missing_and_expired_sources_before_claiming_identity() {
    crate::host_io_scope(async move {
        for expired in [false, true] {
            let mut server = super::recovery_tests::TestRelay::new(false);
            let controller = Controller::new().unwrap();
            let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
            let id = Uuid::new_v4().to_string();
            if expired {
                controller.source(Uuid::new_v4(), &id, true).unwrap();
                controller
                    .state
                    .lock()
                    .unwrap()
                    .sources
                    .get_mut(&id)
                    .unwrap()
                    .expires = Instant::now() - Duration::from_secs(1);
            }
            let relay = server.relay.take().unwrap();
            assert_eq!(
                controller
                    .start_profile_publication(&id, relay, "url".into(), root.path())
                    .await
                    .err(),
                Some("source_unavailable_or_already_started")
            );
            assert!(!root.path().join("broadcast-starts").exists());
            controller.shutdown().await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_controls_work_across_connections_without_transferring_source_ownership() {
    crate::host_io_scope(async move {
        let mut server = super::recovery_tests::TestRelay::new(false);
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        controller.source(owner, &first, true).unwrap();
        controller.source(other, &second, true).unwrap();
        assert_eq!(
            controller
                .control_owned(
                    owner,
                    Control::Start(Box::new(server.relay.take().unwrap()), first.clone())
                )
                .await
                .unwrap()
                .local,
            "running"
        );
        server.event("start");
        let (first_stop, first_stopped) = tokio::sync::watch::channel(false);
        let (second_stop, second_stopped) = tokio::sync::watch::channel(false);
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(first.clone());
            state.selected_owner = Some(owner);
            state.local = "running";
            state.sources.get_mut(&first).unwrap().terminal_stop = Some(first_stop);
            state.sources.get_mut(&second).unwrap().terminal_stop = Some(second_stop);
        }
        assert_eq!(
            controller
                .control_publication(Control::Pause)
                .await
                .unwrap()
                .local,
            "paused"
        );
        assert_eq!(
            controller
                .control_publication(Control::Resume)
                .await
                .unwrap()
                .local,
            "running"
        );
        let status = controller
            .control_publication(Control::Source(second.clone()))
            .await
            .unwrap();
        assert_eq!(status.source_id.as_deref(), Some(second.as_str()));
        assert_eq!(controller.state.lock().unwrap().selected_owner, Some(other));
        assert_eq!(
            controller.source(owner, &second, false).err(),
            Some("source_not_owned")
        );
        assert_eq!(
            controller.control_owned(owner, Control::Stop).await.err(),
            Some("source_not_owned")
        );
        assert_eq!(
            controller
                .control_publication(Control::Stop)
                .await
                .unwrap()
                .local,
            "stopped"
        );
        assert!(*second_stopped.borrow());
        assert!(!*first_stopped.borrow());
        controller.shutdown().await;
        assert!(*first_stopped.borrow());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_controls_cannot_select_or_stop_another_owners_view() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        let other_id = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        controller.source(other, &other_id, true).unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(id.clone());
            state.selected_owner = Some(owner);
            state.local = "running";
            state.sources.get_mut(&other_id).unwrap().terminal_stop = Some(stop);
        }
        let refresh = controller.source(owner, &id, false).unwrap().refresh;
        for action in [
            Control::Pause,
            Control::Resume,
            Control::Stop,
            Control::Source(other_id.clone()),
        ] {
            assert_eq!(
                controller.control_owned(other, action).await.err(),
                Some("source_not_owned")
            );
        }
        assert_eq!(
            controller
                .control_owned(owner, Control::Source(other_id))
                .await
                .err(),
            Some("source_not_owned")
        );
        assert_eq!(
            controller.source(owner, &id, false).unwrap().refresh,
            refresh
        );
        assert_eq!(
            controller.status().unwrap().source_id.as_deref(),
            Some(id.as_str())
        );
        controller
            .control_owned(owner, Control::Stop)
            .await
            .unwrap();
        assert!(!*stopped.borrow());
        controller.shutdown().await;
        assert!(*stopped.borrow());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_sources_clears_pending_and_selected_baseline() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        let owner = Uuid::new_v4();
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        controller.source(owner, &first, true).unwrap();
        controller.source(owner, &second, true).unwrap();
        let before;
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(first);
            state.selected_owner = Some(owner);
            state.local = "running";
            before = state.refresh;
            state.pending = Some(Pending {
                refresh: before,
                bytes: frame("old", 4),
                relay_revision: None,
            });
            let source = state.sources.get_mut(&second).unwrap();
            source.last = Some((before, "old".into(), 99));
            source.content = Some([1; 32]);
        }
        controller
            .control_owned(owner, Control::Source(second.clone()))
            .await
            .unwrap();
        {
            let state = controller.state.lock().unwrap();
            assert!(state.refresh > before);
            assert!(state.pending.is_none());
            let source = state.sources.get(&second).unwrap();
            assert!(source.last.is_none());
            assert!(source.content.is_none());
        }
        controller.unregister(owner, &second).unwrap();
        let status = controller.status().unwrap();
        assert_eq!(status.source_id.as_deref(), Some(second.as_str()));
        assert_eq!(status.local, "unavailable");
        controller.shutdown().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_uuid_retains_owner_after_expiry_and_unregister() {
    crate::host_io_scope(async move {
        let controller = Controller::new().unwrap();
        // This tests synchronous authority transitions, not frame delivery. Stop
        // the worker before staging pending data so it cannot consume the fixture.
        controller.shutdown().await;
        let owner = Uuid::new_v4();
        let hostile = Uuid::new_v4();
        let id = Uuid::new_v4().to_string();
        controller.source(owner, &id, true).unwrap();
        {
            let mut state = controller.state.lock().unwrap();
            state.selected = Some(id.clone());
            state.selected_owner = Some(owner);
            state.local = "running";
            state.pending = Some(Pending {
                refresh: state.refresh,
                bytes: frame("scene", 1),
                relay_revision: None,
            });
        }
        let before = controller.source(owner, &id, false).unwrap().refresh;
        assert!(controller.source(hostile, &id, true).is_err());
        {
            let state = controller.state.lock().unwrap();
            assert_eq!(state.refresh, before);
            assert_eq!(state.local, "running");
            assert!(state.pending.is_some());
        }
        {
            let mut state = controller.state.lock().unwrap();
            state.sources.get_mut(&id).unwrap().expires = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(
            controller.source(hostile, &id, true).err(),
            Some("source_not_owned")
        );
        let replacement = controller.source(owner, &id, true).unwrap();
        assert!(replacement.refresh > before);
        assert!(!replacement.selected);
        assert_eq!(
            controller.status().unwrap().source_id.as_deref(),
            Some(id.as_str())
        );
        controller.unregister(owner, &id).unwrap();
        assert_eq!(
            controller.source(hostile, &id, true).err(),
            Some("source_not_owned")
        );
        assert_eq!(controller.status().unwrap().local, "unavailable");
        assert_eq!(
            controller.status().unwrap().source_id.as_deref(),
            Some(id.as_str())
        );
        controller.shutdown().await;
    })
    .await;
}
