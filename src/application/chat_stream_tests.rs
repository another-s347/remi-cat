use std::time::Duration;

const CHAT_TEST_TIMEOUT: Duration = Duration::from_secs(15);

async fn start_chat_test_application(
    data_dir: &std::path::Path,
    address: std::net::SocketAddr,
) -> Application {
    let model = ModelProfileConfig {
        id: "chat-test".into(),
        name: "Chat test".into(),
        model: "mock-model".into(),
        base_url: Some(format!("http://{address}/v1")),
        thinking: None,
        reasoning_effort: None,
        max_output_tokens: 1024,
        context_tokens: 16_384,
        supports_images: false,
        legacy_short_term_tokens: None,
        overflow_bytes: 16_384,
        context_compaction: bot_core::ContextCompactionMode::Off,
        description: None,
        provider: Some("openai".into()),
        extra_options: Default::default(),
    };
    ApplicationBuilder::new(data_dir)
        .workspace(data_dir)
        .default_model("chat-test")
        .model_profile(model)
        .credentials(std::collections::BTreeMap::from([(
            "OPENAI_API_KEY".into(),
            "test-key".into(),
        )]))
        .discover_hooks(false)
        .include_default_skills(false)
        .file_skills(false)
        .spawn()
        .await
        .unwrap()
}

async fn next_chat_response(
    stream: &mut (impl futures::Stream<Item = anyhow::Result<ChatResponse>> + Unpin),
) -> Option<ChatResponse> {
    tokio::time::timeout(CHAT_TEST_TIMEOUT, stream.next())
        .await
        .expect("chat stream stalled")
        .map(Result::unwrap)
}

#[tokio::test]
async fn application_chat_streams_concurrent_sessions_and_acknowledges_steer() {
    use axum::{body::Body, http, response::Response, routing::post, Json};
    use tokio::sync::Notify;

    let request_started = Arc::new(Notify::new());
    let release_request = Arc::new(Notify::new());
    let model = {
        let request_started = request_started.clone();
        let release_request = release_request.clone();
        move |Json(request): Json<serde_json::Value>| {
            let request_started = request_started.clone();
            let release_request = release_request.clone();
            async move {
                let user = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|message| message["role"] == "user")
                    .unwrap()["content"]
                    .to_string();
                let text = if user.contains("QUEUE_A") {
                    "answer-queued"
                } else if user.contains("STEER_A") {
                    "answer-a-steered"
                } else if user.contains("PROMPT_A") {
                    request_started.notify_one();
                    release_request.notified().await;
                    "answer-a"
                } else {
                    assert!(user.contains("PROMPT_B"), "{user}");
                    "answer-b"
                };
                Response::builder()
                    .header(http::header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(application_e2e_sse_text(text)))
                    .unwrap()
            }
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let app = start_chat_test_application(dir.path(), listener.local_addr().unwrap()).await;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().route("/v1/chat/completions", post(model)),
        )
        .await
        .unwrap();
    });
    let handle = app.handle();
    let a = handle.resolve_session("test", "a").await.unwrap();
    let b = handle.resolve_session("test", "b").await.unwrap();
    let mut first = std::pin::pin!(handle.chat(
        RunRequest::text(&a.id, "PROMPT_A")
            .source(ChannelConfig::new("desktop").sender("test-user", "Test User"))
    ));
    let Some(ChatResponse::Started(first_control)) = next_chat_response(&mut first).await else {
        panic!("first submission did not start a run");
    };
    tokio::time::timeout(CHAT_TEST_TIMEOUT, request_started.notified())
        .await
        .unwrap();

    let mut exclusive = std::pin::pin!(handle.chat(RunRequest::text(&a.id, "BUSY").exclusive()));
    let busy = tokio::time::timeout(CHAT_TEST_TIMEOUT, exclusive.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(busy.to_string(), "session is already running");
    assert!(next_chat_response(&mut exclusive).await.is_none());

    let mut steer = std::pin::pin!(handle.chat(RunRequest::text(&a.id, "STEER_A")));
    assert!(matches!(next_chat_response(&mut steer).await,
        Some(ChatResponse::Steer(receipt)) if receipt.session_id == a.id));
    assert!(next_chat_response(&mut steer).await.is_none());

    let mut queued = std::pin::pin!(handle.chat(RunRequest::text(&a.id, "QUEUE_A").queue_next_turn(true)));
    assert!(matches!(next_chat_response(&mut queued).await,
        Some(ChatResponse::NextTurn(receipt)) if receipt.session_id == a.id));
    assert!(next_chat_response(&mut queued).await.is_none());

    let mut second = std::pin::pin!(handle.chat(RunRequest::text(&b.id, "PROMPT_B")));
    let Some(ChatResponse::Started(second_control)) = next_chat_response(&mut second).await else {
        panic!("other session did not start a run");
    };
    assert_ne!(first_control.id(), second_control.id());
    let mut saw_answer = false;
    let mut second_completion = None;
    while let Some(response) = next_chat_response(&mut second).await {
        assert!(
            second_completion.is_none(),
            "completion must be the last item"
        );
        match response {
            ChatResponse::Event(ApplicationEvent::ResponseCompleted { text, .. }) => {
                assert_eq!(text, "answer-b");
                saw_answer = true;
            }
            ChatResponse::Event(
                ApplicationEvent::Done | ApplicationEvent::Cat(bot_core::CatEvent::Done),
            ) => {
                panic!("the chat stream should expose only its own terminal response");
            }
            ChatResponse::Finished(completion) => second_completion = Some(completion),
            _ => {}
        }
    }
    assert_eq!(second_completion, Some(ChatCompletion::Completed));
    let active = handle.active_runs().await.unwrap();
    assert!(active.iter().all(|run| run.id != second_control.id()));
    assert!(active.iter().any(|run| run.id == first_control.id()));
    assert!(
        saw_answer,
        "another session must complete while the first is waiting"
    );
    release_request.notify_one();
    let mut saw_steer = false;
    while let Some(response) = next_chat_response(&mut first).await {
        if matches!(
            response,
            ChatResponse::Event(ApplicationEvent::Cat(bot_core::CatEvent::SteerInjected(_)))
        ) {
            saw_steer = true;
        }
    }
    assert!(saw_steer, "the active run must receive the steered input");
    app.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn application_chat_ends_once_on_cancellation_or_failure() {
    use axum::{http::StatusCode, routing::post, Json};
    use tokio::sync::Notify;

    let request_started = Arc::new(Notify::new());
    let model = {
        let request_started = request_started.clone();
        move |Json(request): Json<serde_json::Value>| {
            let request_started = request_started.clone();
            async move {
                if request["messages"].to_string().contains("WAIT_FOR_CANCEL") {
                    request_started.notify_one();
                    std::future::pending::<()>().await;
                }
                (StatusCode::BAD_REQUEST, "chat fixture rejected request")
            }
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let app = start_chat_test_application(dir.path(), listener.local_addr().unwrap()).await;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().route("/v1/chat/completions", post(model)),
        )
        .await
        .unwrap();
    });
    let handle = app.handle();
    let session = handle.resolve_session("test", "cancel").await.unwrap();
    let mut cancelled =
        std::pin::pin!(handle.chat(RunRequest::text(session.id, "WAIT_FOR_CANCEL")));
    let Some(ChatResponse::Started(control)) = next_chat_response(&mut cancelled).await else {
        panic!("cancellation test did not start a run");
    };
    tokio::time::timeout(CHAT_TEST_TIMEOUT, request_started.notified())
        .await
        .unwrap();
    assert!(handle.cancel(control.id()).await.unwrap());
    loop {
        match next_chat_response(&mut cancelled).await {
            Some(ChatResponse::Finished(ChatCompletion::Cancelled)) => break,
            Some(ChatResponse::Event(ApplicationEvent::Cat(bot_core::CatEvent::Cancelled))) => {
                panic!("cancellation must arrive as the terminal response");
            }
            Some(ChatResponse::Event(_)) => {}
            response => panic!("expected a cancelled run, got {response:?}"),
        }
    }
    assert!(next_chat_response(&mut cancelled).await.is_none());

    let session = handle.resolve_session("test", "error").await.unwrap();
    let mut failed = std::pin::pin!(handle.chat(RunRequest::text(session.id, "FAIL_REQUEST")));
    assert!(matches!(
        next_chat_response(&mut failed).await,
        Some(ChatResponse::Started(_))
    ));
    loop {
        match tokio::time::timeout(CHAT_TEST_TIMEOUT, failed.next())
            .await
            .unwrap()
        {
            Some(Err(error)) => {
                assert!(
                    error.to_string().contains("chat fixture rejected request"),
                    "{error}"
                );
                break;
            }
            Some(Ok(ChatResponse::Event(ApplicationEvent::Cat(bot_core::CatEvent::Error(
                error,
            ))))) => {
                panic!("failure must arrive as the terminal error: {error}");
            }
            Some(Ok(ChatResponse::Event(_))) => {}
            response => panic!("expected a run error, got {response:?}"),
        }
    }
    assert!(next_chat_response(&mut failed).await.is_none());
    app.shutdown().await.unwrap();
    server.abort();
}
