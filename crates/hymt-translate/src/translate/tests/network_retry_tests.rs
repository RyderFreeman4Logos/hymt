use super::*;

#[tokio::test]
async fn interrupted_validated_stream_replays_only_complete_chunk() {
    let server = start_capturing_mock_server(vec![
        MockResponse::InterruptedSse(sse_token_body("discard interrupted draft")),
        MockResponse::Sse(vec!["complete chunk".into()]),
    ])
    .await;
    let config = make_stream_config(&server.endpoint_url);
    // Explicit buffering keeps interrupted attempts private before replay.
    let contents = std::fs::read_to_string(config.path())
        .unwrap()
        .replace("warn_only = false\n", "");
    std::fs::write(config.path(), contents).unwrap();
    let config = HotConfig::from_path(config.path()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let history = HistoryDB::new(dir.path().join("history.db"));
    let (outcome, printed) = translate_and_render_stdout_with_mode(
        "This source chunk must be sent completely on every network attempt.",
        &config,
        &fallback_segmenter(),
        &history,
        StreamOutputMode::Validated,
    )
    .await
    .unwrap();
    assert_eq!(outcome.trim(), "complete chunk");
    assert_eq!(printed, "complete chunk\n");
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], requests[1]);
    let saved = history.fetch_recent(Some(2)).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].output_text.as_deref().unwrap().trim(),
        "complete chunk"
    );
}

#[tokio::test]
async fn exhausted_network_budget_does_not_publish_or_save_a_partial_chunk() {
    let server = start_capturing_mock_server(vec![
        MockResponse::InterruptedSse(sse_token_body("first unpublished draft")),
        MockResponse::InterruptedSse(sse_token_body("second unpublished draft")),
    ])
    .await;
    let config = make_stream_config(&server.endpoint_url);
    let client = TranslationClient::new(config.clone()).unwrap();
    let segmenter = fallback_segmenter();
    let dir = tempfile::tempdir().unwrap();
    let history = HistoryDB::new(dir.path().join("history.db"));
    let ctx = TranslationCtx {
        config: &config,
        client: &client,
        segmenter: &segmenter,
        history: &history,
        cache_enabled: true,
    };
    let (tx, mut rx) = mpsc::channel(64);
    let result = translate_text_stream_with_mode(
        "This source chunk must not disappear after a network interruption.",
        "zh",
        &TemplateType::Default,
        &PromptOpts::default(),
        &ctx,
        StreamOutputMode::Validated,
        tx,
    )
    .await;
    assert!(format!("{:#}", result.unwrap_err()).contains("segment 1"));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .is_none(),
        "partial output or AllDone escaped"
    );
    assert!(history.fetch_recent(Some(10)).unwrap().is_empty());
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn named_strict_translation_keeps_admitted_budget_after_mid_retry_refresh() {
    for next_cap in [100, 256] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
[profiles.local.endpoint]
url = "http://{address}/v1"
backend = "llama_cpp"
profile = "hy_mt2_7b"
model = "fixture"

[profiles.local.backend]
total_context = 4096
per_request_context = 4096

[profiles.local.translation]
max_output_tokens = 4095
strict_backend_preflight = true
max_retries = 0
timeout = 90

[profiles.local.completeness]
max_retries = 1
"#
            ),
        )
        .unwrap();
        let config = HotConfig::named_from_path(path, "local").unwrap();
        let client = TranslationClient::new(config.clone()).unwrap();
        let history = HistoryDB::new(dir.path().join("history.db"));
        let segmenter = fallback_segmenter();
        let ctx = TranslationCtx {
            config: &config,
            client: &client,
            segmenter: &segmenter,
            history: &history,
            cache_enabled: false,
        };
        let template = TemplateType::Default;
        let opts = PromptOpts::default();
        let translation = translate_text("Hello world.", "zh", &template, &opts, &ctx);
        tokio::pin!(translation);
        tokio::select! {
            result = &mut translation => panic!("translation returned before refresh: {result:?}"),
            () = async {
                let (get, socket) = named_runtime_request(&listener).await;
                assert!(get.starts_with("GET /props "));
                reply_with_cap(socket, 100).await;
                let (post, socket) = named_runtime_request(&listener).await;
                assert!(post.starts_with("POST /v1/chat/completions "));
                assert!(post.contains(r#""max_tokens":100"#), "{post}");

                // Advance only the monotonic clock while the first response is held.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(61)).await;
                tokio::time::resume();
                write_mock_response(
                    socket,
                    MockResponse::JsonWithFinishReason {
                        content: "partial".into(),
                        finish_reason: "length".into(),
                    },
                )
                .await
                .unwrap();

                let (get, socket) = named_runtime_request(&listener).await;
                assert!(get.starts_with("GET /props "), "{get}");
                reply_with_cap(socket, next_cap).await;
            } => {},
        }
        if next_cap == 100 {
            let (result, ()) = tokio::join!(translation, async {
                let (post, socket) = named_runtime_request(&listener).await;
                assert!(post.starts_with("POST /v1/chat/completions "));
                assert!(post.contains(r#""max_tokens":100"#), "{post}");
                write_mock_response(socket, MockResponse::Json("译文".into()))
                    .await
                    .unwrap();
            });
            assert_eq!(result.unwrap().text, "译文");
        } else {
            let result = tokio::select! {
                result = translation => result,
                (request, _) = named_runtime_request(&listener) => {
                    panic!("request escaped after a changed runtime: {request}");
                }
            };
            assert!(format!("{:#}", result.unwrap_err())
                .contains("inference scope changed after planning"));
            let next = translate_text("Hello world.", "zh", &template, &opts, &ctx);
            let (outcome, ()) = tokio::join!(next, async {
                let (post, socket) = named_runtime_request(&listener).await;
                assert!(post.starts_with("POST /v1/chat/completions "), "{post}");
                assert!(post.contains(r#""max_tokens":256"#), "{post}");
                assert!(!post.to_ascii_lowercase().contains("x-hymt-cache-bypass:"));
                write_mock_response(socket, MockResponse::Json("新译文".into()))
                    .await
                    .unwrap();
            });
            assert_eq!(outcome.unwrap().text, "新译文");
        }
    }
}

async fn named_runtime_request(listener: &TcpListener) -> (String, TcpStream) {
    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let request = read_http_request(&mut socket).await.unwrap();
    (String::from_utf8(request).unwrap(), socket)
}

async fn reply_with_cap(mut socket: TcpStream, cap: u32) {
    let body = serde_json::json!({
        "model_alias": "fixture", "n_ctx": 4096, "n_ctx_per_seq": 4096,
        "default_generation_settings": {"n_predict": cap},
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}
