use super::*;
use crate::async_scorer::authorization::ScoreAuthorization;
use crate::async_scorer::conversation::ConversationBackend;
use crate::async_scorer::conversation::ConversationRequest;
use crate::async_scorer::sampler::LunaSampler;
use crate::async_scorer::sampler::LunaSamplerError;
use crate::async_scorer::sampler::LunaSamplingRequest;
use crate::async_scorer::sampler::SampledScore;
use crate::async_scorer::sampler::tests::sample_request;
use crate::async_scorer::sampler::tests::sampler_config;
use crate::async_scorer::score::PendingScore;
use crate::async_scorer::transcript::ContextInput;
use codex_extension_api::ThreadStopInput;
use codex_guardian_context::ContextTarget;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::start_streaming_sse_server;
use pretty_assertions::assert_eq;

async fn pending_request(
    fixture: &GuardianFailureFixture,
    label: &str,
) -> Result<(
    ConversationRequest,
    impl std::future::Future<
        Output = Result<Result<String, LunaSamplerError>, tokio::sync::oneshot::error::RecvError>,
    >,
)> {
    let thread = Arc::clone(&fixture.test.codex);
    let config = thread
        .thread_extension_data()
        .get::<GuardianV2Config>()
        .unwrap();
    let history = thread.conversation_history_snapshot().await;
    let instructions = config.render_classifier_instructions(TEST_GUARDIAN_POLICY, "");
    let evidence = config.transcript.collect_context(ContextInput {
        target: ContextTarget::Async,
        history: history.as_ref(),
        root_conversation: &[],
        root_conversation_candidates: None,
        trusted_user_answers: &[],
        planned_action: None,
        permissions: None,
        previous_reviews: None,
        trusted_tool: None,
        trusted_skill_paths: &[],
        node_repl_images: None,
    })?;
    let (ready, score) = tokio::sync::oneshot::channel();
    let authorization = ScoreAuthorization::current(&thread, &Default::default()).await;
    let pending_score = PendingScore {
        progress: Arc::clone(
            &ConversationBackend::for_turn(
                thread.thread_extension_data(),
                thread.thread_extension_data(),
            )
            .unwrap()
            .progress,
        ),
        index: 0,
        max_lag: config.max_tool_call_lag,
    };
    Ok((
        ConversationRequest {
            evidence,
            max_input_tokens: thread
                .thread_extension_data()
                .get::<LunaSampler>()
                .expect("test sampler")
                .max_input_tokens(),
            reset_token_limit: config.async_classifier_conversation_token_limit,
            authorization,
            thread,
            ready,
            metrics: None,
            pending_score,
            sampled_at: std::time::SystemTime::now(),
            sampling: LunaSamplingRequest {
                instructions,
                input: Vec::new(),
                ..sample_request(label)
            },
        },
        async move { score.await.map(|result| result.map(SampledScore::accept)) },
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_revisions_keep_separate_classifier_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    const OLD_SCORE: &str = "old-policy-score";
    const NEW_SCORE: &str = "new-policy-score";
    const RESUMED_SCORE: &str = "resumed-policy-score";

    let fixture = GuardianFailureFixture::new().await?;
    let store = fixture.test.codex.thread_extension_data();
    let server = responses::start_mock_server().await;
    let outputs = [OLD_SCORE, NEW_SCORE, RESUMED_SCORE];
    let events =
        outputs.map(|id| responses::sse(vec![ev_assistant_message(id, "low"), ev_completed(id)]));
    let mock = responses::mount_sse_sequence(&server, Vec::from(events)).await;
    let previous = ConversationBackend::new(
        Arc::new(LunaSampler::new(sampler_config(server.uri()))),
        /*revision*/ 0,
        /*metrics*/ None,
    );
    let classify = async |backend: &ConversationBackend, label| -> Result<()> {
        let (mut request, score) = pending_request(&fixture, label).await?;
        let (index, reservation) =
            backend.reserve(|| observe_unscored_call(&backend.progress, store));
        request.pending_score.progress = Arc::clone(&backend.progress);
        request.pending_score.index = index;
        reservation?.prepare(request).await.unwrap().run().await;
        assert_eq!(score.await??, "low");
        Ok(())
    };

    // Each sample commits before the next starts, with the same instructions and authorization.
    classify(&previous, OLD_SCORE).await?;
    let current = previous.for_policy(/*revision*/ 1);
    classify(&current, NEW_SCORE).await?;
    classify(&previous, RESUMED_SCORE).await?;

    let retained_outputs = mock
        .requests()
        .into_iter()
        .map(|request| {
            request
                .input()
                .into_iter()
                .filter_map(|item| outputs.into_iter().find(|id| item["id"] == *id))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(retained_outputs, [vec![], vec![], vec![OLD_SCORE]]);
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_preparation_does_not_block_newer_requests_and_capacity_is_bounded() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let fixture = GuardianFailureFixture::with_config(
        "[features.guardianv2]\nasync_classifier_mode = 'conversation'",
    )
    .await?;
    let sampler = Arc::new(LunaSampler::new(sampler_config(server.uri())));
    fixture
        .test
        .codex
        .thread_extension_data()
        .remove::<ConversationBackend>();
    ConversationBackend::install(
        fixture.test.codex.thread_extension_data(),
        ConversationBackend::new(sampler, /*revision*/ 0, /*metrics*/ None),
    );
    let events = ["C", "B", "A", "D"].map(|label| {
        responses::sse(vec![
            ev_assistant_message(&format!("score-{label}"), "low"),
            ev_completed(label),
        ])
    });
    let mock = responses::mount_sse_sequence(&server, events.to_vec()).await;
    let backend = ConversationBackend::for_turn(
        fixture.test.codex.thread_extension_data(),
        fixture.test.codex.thread_extension_data(),
    )
    .unwrap();
    let store = fixture.test.codex.thread_extension_data();
    let turn_store = ExtensionData::new("approval-turn");
    turn_store.insert_arc(store.get::<Config>().expect("captured test config"));
    let progress = &backend.progress;
    let mut reservations = (0..16)
        .map(|index| backend.reserve(|| index).1.unwrap())
        .collect::<Vec<_>>();
    let (request, score) = pending_request(&fixture, "dropped").await?;
    let reservation = reservations.pop().unwrap();
    let prepared = reservation.prepare(request).await.unwrap();
    assert!(matches!(
        backend.for_policy(/*revision*/ 1).reserve(|| 0).1,
        Err(LunaSamplerError::QueueFull)
    ));
    drop(prepared);
    assert!(score.await.is_err());
    reservations.push(backend.reserve(|| 15).1.unwrap());
    fixture.score_tool(ToolName::plain("read_file")).await;
    let cached = progress.inspect(/*call_id*/ None);
    assert!(cached.has_unscored_failure);
    assert_eq!(cached.action_risk, Some(1.0));
    assert_eq!(
        cached_approval(
            &fixture.registry,
            store,
            &turn_store,
            "review action",
            /*metrics*/ None
        )
        .await,
        None
    );
    let c = reservations.remove(/*index*/ 2);
    let b = reservations.remove(/*index*/ 1);
    let a = reservations.remove(/*index*/ 0);
    drop(reservations);
    // C must complete while A and B are still preparing. Their later completions
    // must neither read C's future evidence nor replace its retained history.
    for (reservation, label) in [(c, "C"), (b, "B"), (a, "A")] {
        let (request, score) = pending_request(&fixture, label).await?;
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
            let prepared = reservation.prepare(request).await.unwrap();
            prepared.run().await;
        })
        .await?;
        assert_eq!(score.await??, "low");
    }
    let (request, score) = pending_request(&fixture, "D").await?;
    let reservation = backend.reserve(|| 3).1.unwrap();
    let prepared = reservation.prepare(request).await.unwrap();
    prepared.run().await;
    assert_eq!(score.await??, "low");
    let requests = mock.requests();
    let turns = requests
        .iter()
        .map(|request| {
            request.body_json()["client_metadata"]["parent_turn_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(turns, ["C", "B", "A", "D"]);
    let retained = requests
        .iter()
        .map(|request| {
            request
                .input()
                .into_iter()
                .filter_map(|item| {
                    item["id"]
                        .as_str()
                        .filter(|id| id.starts_with("score-"))
                        .map(str::to_owned)
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        retained,
        [vec![], vec![], vec![], vec!["score-C".to_owned()]]
    );
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_authorization_expiry_and_stopped_generations_reject_preparation() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let fixture = GuardianFailureFixture::with_config(
        "[features.guardianv2]\nasync_classifier_mode = 'conversation'",
    )
    .await?;
    // Preparation would fail with InputTooLarge if it ran before the expiry check.
    let mut config = sampler_config(server.uri());
    config.max_input_tokens = 0;
    let sampler = Arc::new(LunaSampler::new(config));
    fixture
        .test
        .codex
        .thread_extension_data()
        .remove::<ConversationBackend>();
    ConversationBackend::install(
        fixture.test.codex.thread_extension_data(),
        ConversationBackend::new(sampler, /*revision*/ 0, /*metrics*/ None),
    );
    let thread_store = fixture.test.codex.thread_extension_data();
    let backend = ConversationBackend::for_turn(thread_store, thread_store).unwrap();
    let (mut request, score) = pending_request(&fixture, "expired").await?;
    request.pending_score.max_lag = 0;
    let progress = Arc::clone(&request.pending_score.progress);
    let (index, expired) = backend.reserve(|| observe_unscored_call(&progress, thread_store));
    request.pending_score.index = index;
    let expired = expired.unwrap();
    let current_index = observe_unscored_call(&progress, thread_store);
    assert!(expired.prepare(request).await.is_none());
    assert!(matches!(score.await?, Err(LunaSamplerError::Superseded)));

    let blocker = backend.reserve(|| 0).1.unwrap();
    let stale = backend.reserve(|| 0).1.unwrap();
    let (mut request, score) = pending_request(&fixture, "stale").await?;
    request.pending_score.index = current_index;
    fixture
        .test
        .codex
        .inject_response_items(vec![user_instruction(
            "Stop. Do not inspect any more files.",
        )])
        .await?;
    assert!(stale.prepare(request).await.is_none());
    drop(blocker);
    assert!(matches!(score.await?, Err(LunaSamplerError::Superseded)));
    let stopped = backend.reserve(|| 0).1.unwrap();
    let (mut request, score) = pending_request(&fixture, "stopped").await?;
    request.pending_score.index = current_index;
    drop(backend);
    fixture.registry.thread_lifecycle_contributors()[0]
        .on_thread_stop(ThreadStopInput {
            session_store: &fixture.session_store,
            thread_store,
        })
        .await;
    assert!(stopped.prepare(request).await.is_none());
    assert!(matches!(score.await?, Err(LunaSamplerError::Superseded)));
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method.as_str() != "POST")
    );
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_reviews_recheck_expiry_authorization_and_stopped_generations() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = responses::start_mock_server().await;
    let fixture = GuardianFailureFixture::with_config(
        "[features.guardianv2]\nasync_classifier_mode = 'conversation'",
    )
    .await?;
    let config = sampler_config(server.uri());
    let sampler = Arc::new(LunaSampler::new(config));
    fixture
        .test
        .codex
        .thread_extension_data()
        .remove::<ConversationBackend>();
    ConversationBackend::install(
        fixture.test.codex.thread_extension_data(),
        ConversationBackend::new(sampler, /*revision*/ 0, /*metrics*/ None),
    );
    let thread_store = fixture.test.codex.thread_extension_data();
    let backend = ConversationBackend::for_turn(thread_store, thread_store).unwrap();
    let (mut request, score) = pending_request(&fixture, "expired").await?;
    request.pending_score.max_lag = 0;
    let progress = Arc::clone(&request.pending_score.progress);
    let (index, expired) = backend.reserve(|| observe_unscored_call(&progress, thread_store));
    request.pending_score.index = index;
    let expired = expired.unwrap();
    let prepared = expired.prepare(request).await.unwrap();
    let current_index = observe_unscored_call(&progress, thread_store);
    prepared.run().await;
    assert!(matches!(score.await?, Err(LunaSamplerError::Superseded)));

    let blocker = backend.reserve(|| 0).1.unwrap();
    let stale = backend.reserve(|| 0).1.unwrap();
    let (mut request, score) = pending_request(&fixture, "stale").await?;
    request.pending_score.index = current_index;
    let prepared = stale.prepare(request).await.unwrap();
    fixture
        .test
        .codex
        .inject_response_items(vec![user_instruction(
            "Stop. Do not inspect any more files.",
        )])
        .await?;
    prepared.run().await;
    drop(blocker);
    assert!(matches!(score.await?, Err(LunaSamplerError::Superseded)));
    let stopped = backend.reserve(|| 0).1.unwrap();
    let (mut request, score) = pending_request(&fixture, "stopped").await?;
    request.pending_score.index = current_index;
    let prepared = stopped.prepare(request).await.unwrap();
    drop(backend);
    fixture.registry.thread_lifecycle_contributors()[0]
        .on_thread_stop(ThreadStopInput {
            session_store: &fixture.session_store,
            thread_store,
        })
        .await;
    prepared.run().await;
    assert!(matches!(score.await?, Err(LunaSamplerError::Superseded)));
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.method.as_str() != "POST")
    );
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflight_skips_only_after_score_and_history_are_superseded() -> Result<()> {
    skip_if_no_network!(Ok(()));
    for (retain_newer, publish_newer, risk) in [
        (true, false, 0.0),
        (false, true, 0.0),
        (true, true, 0.0),
        (true, true, 1.0),
    ] {
        let fixture = GuardianFailureFixture::with_config(
            "[features.guardianv2]\nasync_classifier_mode = 'conversation'",
        )
        .await?;
        let store = fixture.test.codex.thread_extension_data();
        let turn_store = ExtensionData::new("approval-turn");
        turn_store.insert_arc(store.get::<Config>().expect("captured test config"));
        let mut cached = cached_score(store).unwrap();
        cached.scores.insert("action_risk".to_owned(), risk);
        set_cached_score(store, cached);
        let server = responses::start_mock_server().await;
        let mut events = vec![responses::sse(vec![
            responses::ev_output_text_delta("low"),
            ev_assistant_message("newer", if retain_newer { "low" } else { "lowhigh" }),
            ev_completed("newer"),
        ])];
        if !(retain_newer && publish_newer) {
            events.push(responses::sse(vec![
                ev_assistant_message("older", "low"),
                ev_completed("older"),
            ]));
        }
        let mock = responses::mount_sse_sequence(&server, events).await;
        let backend = ConversationBackend::new(
            Arc::new(LunaSampler::new(sampler_config(server.uri()))),
            /*revision*/ 0,
            /*metrics*/ None,
        );
        let (request, older_score) = pending_request(&fixture, "older").await?;
        let older = backend
            .reserve(|| 0)
            .1
            .unwrap()
            .prepare(request)
            .await
            .unwrap();
        let (request, newer_score) = pending_request(&fixture, "newer").await?;
        let authorization = request.authorization.clone();
        backend
            .reserve(|| 1)
            .1
            .unwrap()
            .prepare(request)
            .await
            .unwrap()
            .run()
            .await;
        assert_eq!(newer_score.await??, "low");
        let progress = ConversationBackend::for_turn(store, store)
            .map(|cache| Arc::clone(&cache.progress))
            .unwrap();
        if publish_newer {
            seed_cached_score(&progress, store, /*index*/ 1, authorization);
        }
        let before = progress.inspect(/*call_id*/ None);
        let approval_before = cached_approval(
            &fixture.registry,
            store,
            &turn_store,
            r#"{"tool":"mcp_tool_call","server":"node_repl"}"#,
            /*metrics*/ None,
        )
        .await;
        assert_eq!(
            approval_before,
            if risk == 0.0 {
                Some(ReviewDecision::Approved)
            } else {
                None
            }
        );
        older.run().await;
        if retain_newer && publish_newer {
            assert!(matches!(
                older_score.await?,
                Err(LunaSamplerError::Superseded)
            ));
            assert_eq!(mock.requests().len(), 1);
        } else {
            assert_eq!(older_score.await??, "low");
            let requests = mock.requests();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].input().iter().all(|item| item["id"] != "newer"));
        }
        // Skipping inference must not publish an approval, age coverage, or fail closed.
        assert_eq!(progress.inspect(/*call_id*/ None), before);
        assert_eq!(
            cached_approval(
                &fixture.registry,
                store,
                &turn_store,
                r#"{"tool":"mcp_tool_call","server":"node_repl"}"#,
                /*metrics*/ None
            )
            .await,
            approval_before
        );
        fixture.test.codex.shutdown_and_wait().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_classification_skips_after_newer_score_and_history_complete() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let fixture = GuardianFailureFixture::with_config(
        "[features.guardianv2]\nasync_classifier_mode = 'conversation'",
    )
    .await?;
    let server = responses::start_mock_server().await;
    let mock = responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_output_text_delta("low"),
            ev_assistant_message("newer", "low"),
            ev_completed("newer"),
        ]),
    )
    .await;
    let store = fixture.test.codex.thread_extension_data();
    store.insert(LunaSampler::new(sampler_config(server.uri())));
    store.remove::<ConversationBackend>();
    ConversationBackend::install(
        store,
        ConversationBackend::new(
            store.get::<LunaSampler>().unwrap(),
            /*revision*/ 0,
            Some(store.get::<RecordingMetrics>().unwrap()),
        ),
    );
    let backend = ConversationBackend::for_turn(store, store).unwrap();
    // Leave two slots for real classifications. The newer request releases its slot
    // only after committing history, so admission below provides a completion barrier.
    let held = (0..14)
        .map(|_| backend.reserve(|| 0).1.unwrap())
        .collect::<Vec<_>>();
    let progress = &backend.progress;
    let mut updates = progress.updates.subscribe();
    let metrics = store.get::<RecordingMetrics>().unwrap();
    let turn_store = ExtensionData::new("turn-1");
    turn_store.insert_arc(store.get::<Config>().expect("captured test config"));
    let tool_name = ToolName::plain("read_file");
    let payload = ToolPayload::Function {
        arguments: r#"{"path":"README.md"}"#.to_owned(),
    };
    let history = fixture.test.codex.conversation_history_snapshot().await;
    let observe = |call_id, permissions| {
        fixture.registry.tool_lifecycle_contributors()[0].on_tool_start(ToolStartInput {
            sampling_model: "gpt-5.5",
            serving_assessment: None,
            guardian_probe: Some(true),
            permissions,
            session_store: &fixture.session_store,
            thread_store: store,
            turn_store: &turn_store,
            turn_id: "turn-1",
            root_turn_id: None,
            call_id,
            originating_item_id: None,
            tool_name: &tool_name,
            mcp_tool: None,
            payload: &payload,
            conversation_history: Arc::clone(&history),
            source: ToolCallSource::Direct,
        })
    };
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, delayed) = tokio::sync::oneshot::channel();
    let older = observe(
        "older",
        Box::pin(async {
            entered.send(()).unwrap();
            delayed.await.unwrap();
            Some(Default::default())
        }),
    );
    tokio::pin!(older);
    tokio::select! {
        result = waiting => result?,
        () = &mut older => panic!("older observation must wait for permissions"),
    }
    observe("newer", Box::pin(async { Some(Default::default()) })).await;
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        while cached_score(store)
            .and_then(|score| score.call_id)
            .as_deref()
            != Some("newer")
        {
            updates.changed().await.unwrap();
        }
        loop {
            match backend.reserve(|| 0).1 {
                Ok(completed) => break drop(completed),
                Err(LunaSamplerError::QueueFull) => tokio::task::yield_now().await,
                Err(error) => panic!("unexpected admission failure: {error}"),
            }
        }
    })
    .await?;
    let score_before = cached_score(store);
    let progress_before = progress.inspect(/*call_id*/ None);
    release.send(()).unwrap();
    older.await;
    // Wait for the real Classification::run task to finish its superseded path.
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        loop {
            let finished = metrics.0.lock().unwrap().iter().any(|metric| {
                matches!(metric, RecordedMetric::Counter(name, _, tags)
                    if name == CLASSIFICATION_METRIC
                        && tags.iter().any(|(key, value)| key == "outcome" && value == "superseded"))
            });
            if finished {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(cached_score(store), score_before);
    assert_eq!(progress.inspect(/*call_id*/ None), progress_before);
    drop(held);
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expiry_preserves_the_completed_checkpoint_and_transcript_cursor() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let fixture = GuardianFailureFixture::with_config(
        "[features.guardianv2]\nasync_classifier_mode = 'conversation'",
    )
    .await?;
    let store = fixture.test.codex.thread_extension_data();
    let progress = ConversationBackend::for_turn(store, store)
        .map(|cache| Arc::clone(&cache.progress))
        .unwrap();
    let (release_expired, finish_expired) = tokio::sync::oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![
                ev_assistant_message("checkpoint", "low"),
                ev_completed("checkpoint"),
            ]),
        }],
        vec![
            StreamingSseChunk {
                gate: None,
                body: responses::sse(vec![
                    responses::ev_response_created("expired"),
                    responses::ev_output_text_delta("low"),
                    ev_assistant_message("uncommitted", "low"),
                ]),
            },
            StreamingSseChunk {
                gate: Some(finish_expired),
                body: responses::sse(vec![ev_completed("expired")]),
            },
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: responses::sse(vec![
                ev_assistant_message("resumed", "low"),
                ev_completed("resumed"),
            ]),
        }],
    ])
    .await;
    let backend = ConversationBackend::new(
        Arc::new(LunaSampler::new(sampler_config(format!(
            "{}/v1",
            server.uri()
        )))),
        /*revision*/ 0,
        /*metrics*/ None,
    );
    let (mut request, score) = pending_request(&fixture, "checkpoint").await?;
    let (index, reservation) = backend.reserve(|| observe_unscored_call(&progress, store));
    request.pending_score.index = index;
    let reservation = reservation.unwrap();
    let prepared = reservation.prepare(request).await.unwrap();
    prepared.run().await;
    assert_eq!(score.await??, "low");

    // This evidence is beyond the committed cursor. A cancelled review must not
    // advance that cursor or cause its evidence to disappear from the next delta.
    fixture
        .test
        .codex
        .inject_response_items(vec![serde_json::from_value(
            responses::ev_function_call(
                "observed-after-checkpoint",
                "read_file",
                r#"{"path":"evidence-after-checkpoint"}"#,
            )["item"]
                .clone(),
        )?])
        .await?;
    let (mut request, early_score) = pending_request(&fixture, "expired").await?;
    let (index, reservation) = backend.reserve(|| observe_unscored_call(&progress, store));
    request.pending_score.index = index;
    let reservation = reservation.unwrap();
    let prepared = reservation.prepare(request).await.unwrap();
    let expired = tokio::spawn(prepared.run());
    assert_eq!(early_score.await??, "low");
    // Keep completion gated even after the early score, then expire the request.
    for _ in 0..3 {
        observe_unscored_call(&progress, store);
    }
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, expired).await??;
    let (mut request, score) = pending_request(&fixture, "resumed").await?;
    let (index, reservation) = backend.reserve(|| observe_unscored_call(&progress, store));
    request.pending_score.index = index;
    let reservation = reservation.unwrap();
    let prepared = reservation.prepare(request).await.unwrap();
    prepared.run().await;
    assert_eq!(
        tokio::time::timeout(ASYNC_TEST_TIMEOUT, score).await???,
        "low"
    );

    let requests = server.requests().await;
    assert_eq!(requests.len(), 3);
    let checkpoint: serde_json::Value = serde_json::from_slice(&requests[0])?;
    let resumed: serde_json::Value = serde_json::from_slice(&requests[2])?;
    let prefix = checkpoint["input"].as_array().unwrap();
    let input = resumed["input"].as_array().unwrap();
    assert_eq!(&input[..prefix.len()], prefix);
    assert_eq!(
        input
            .iter()
            .filter(|item| item["role"] == "assistant")
            .filter_map(|item| item["id"].as_str())
            .collect::<Vec<_>>(),
        ["checkpoint"],
    );
    let delta = serde_json::to_string(&input[prefix.len()..])?;
    assert!(delta.contains("TRANSCRIPT DELTA START"));
    assert_eq!(delta.matches("evidence-after-checkpoint").count(), 1);

    drop(release_expired);
    drop(backend);
    fixture.test.codex.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn expiry_discards_a_queued_score_without_recording_success() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let fixture = GuardianFailureFixture::new().await?;
    let store = fixture.test.codex.thread_extension_data();
    let server = responses::start_mock_server().await;
    responses::mount_sse_once(
        &server,
        responses::sse(vec![
            responses::ev_output_text_delta("low"),
            ev_assistant_message("score", "low"),
            ev_completed("score"),
        ]),
    )
    .await;
    let metrics = Arc::new(crate::async_scorer::sampler::tests::RecordingMetrics::default());
    let mut config = sampler_config(server.uri());
    config.metrics = Some(metrics.clone());
    let backend = ConversationBackend::new(
        Arc::new(LunaSampler::new(config)),
        /*revision*/ 0,
        /*metrics*/ None,
    );
    let (mut request, score) = pending_request(&fixture, "queued").await?;
    request.pending_score.max_lag = 0;
    let (index, reservation) =
        backend.reserve(|| observe_unscored_call(&request.pending_score.progress, store));
    request.pending_score.index = index;
    let pending_score = request.pending_score.clone();
    // Finish the worker while the score stays queued and the consumer remains unpolled.
    let reservation = reservation.unwrap();
    tokio::time::timeout(ASYNC_TEST_TIMEOUT, async {
        let prepared = reservation.prepare(request).await.unwrap();
        prepared.run().await;
    })
    .await?;
    assert!(
        !metrics
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|metric| metric.0 == "codex.guardian_v2.sampling.retry_outcome")
    );
    observe_unscored_call(&pending_score.progress, store);
    tokio::select! {
        biased;
        () = pending_score.expired() => {},
        _ = score => panic!("expired score was accepted"),
    }
    metrics.assert_outcome("superseded", /*attempts*/ 1, "superseded");
    fixture.test.codex.shutdown_and_wait().await?;
    Ok(())
}
