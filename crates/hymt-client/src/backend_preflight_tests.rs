use super::*;
use hymt_core::config::HotConfig;
use hymt_core::runtime::BackendVerificationStatus;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static NEXT_PREFLIGHT_CONFIG_ID: AtomicUsize = AtomicUsize::new(0);

fn config_for(endpoint: &str, strict: bool) -> HotConfig {
    let id = NEXT_PREFLIGHT_CONFIG_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "hymt-client-preflight-{}-{id}.toml",
        std::process::id()
    ));
    std::fs::write(
        &path,
        format!(
            "[endpoint]\nurl = \"{endpoint}\"\nmodel = \"served-model\"\nbackend = \"llama_cpp\"\n\n[backend]\ntotal_context = 16384\nparallel_slots = 1\n\n[translation]\nmax_retries = 0\nstrict_backend_preflight = {strict}\n"
        ),
    )
    .expect("write config fixture");
    HotConfig::from_path(&path).expect("load config fixture")
}

fn profile_rebind_fixture(
    path: &std::path::Path,
    address: std::net::SocketAddr,
) -> (HotConfig, HotConfig) {
    std::fs::write(
        path,
        format!(
            r#"
[endpoint]
url = "http://{address}/v1"
model = "default-model"
backend = "openai_compatible"

[profiles.local.endpoint]
url = "http://{address}/v1"
model = "named-model"
backend = "openai_compatible"

[profiles.local.backend]
per_request_context = 8192

[profiles.local.translation]
max_output_tokens = 1024
strict_backend_preflight = true
max_retries = 0
"#
        ),
    )
    .unwrap();
    (
        HotConfig::from_path(path).unwrap(),
        HotConfig::named_from_path(path, "local").unwrap(),
    )
}

#[tokio::test]
async fn ordinary_compatible_preflight_matches_the_configured_model() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (config, _) = profile_rebind_fixture(
        &dir.path().join("config.toml"),
        listener.local_addr().unwrap(),
    );
    let client = TranslationClient::new(config).unwrap();
    let server = tokio::spawn(async move {
        for body in [
            r#"{"data":[{"id":"other"},{"id":"default-model","version":2}]}"#,
            r#"{"data":[{"id":"default-model"}]}"#,
            r#"{"data":[{"id":"other"}]}"#,
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(read_http_request(&mut socket)
                .await
                .starts_with("GET /v1/models "));
            respond_json(&mut socket, body).await;
        }
    });
    let report = client.inspect_backend().await.unwrap();
    assert_eq!(
        report.runtime.served_model.as_deref(),
        Some("default-model")
    );
    assert!(report.runtime.is_verified());
    assert_eq!(report.runtime.model_metadata.unwrap()["version"], 2);
    assert!(report.warnings.is_empty());
    let second = dir.path().join("second.toml");
    let url = client.inner.config.endpoint_url();
    std::fs::write(
        &second,
        format!(
            r#"[endpoint]
url = "{url}"
model = "missing"
backend = "openai_compatible"
[translation]
strict_backend_preflight = true
max_retries = 0
"#
        ),
    )
    .unwrap();
    let rebound = client
        .with_config(HotConfig::from_path(&second).unwrap())
        .unwrap();
    assert!(matches!(
        rebound.preflight_backend().await,
        Err(ClientError::BackendPreflight(_))
    ));
    let absent = client.inspect_backend().await.unwrap();
    assert!(!absent.runtime.is_verified());
    assert!(absent.runtime.served_model.is_none());
    server.await.unwrap();
}

#[tokio::test]
async fn rebinding_named_profile_disables_ordinary_redirect_policy() {
    let fixture = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (ordinary, named) = profile_rebind_fixture(&fixture.path().join("config.toml"), address);
    let client = TranslationClient::new(ordinary).unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut socket).await;
            if request.starts_with("GET /v1/models ") {
                socket
                    .write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .unwrap();
            } else {
                assert!(request.starts_with("GET /redirected "), "{request}");
                respond_json(&mut socket, "{}").await;
            }
        }
    });
    let url = format!("http://{address}/v1/models");
    let status = |http: reqwest::Client| {
        let url = url.clone();
        async move { http.get(url).send().await.unwrap().status() }
    };
    assert_eq!(status(client.inner.http.clone()).await, 200);
    let rebound = client.with_config(named).unwrap();
    assert_eq!(status(rebound.inner.http.clone()).await, 307);
    server.abort();
}

#[tokio::test]
async fn rebinding_named_profile_rediscovers_runtime() {
    let fixture = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (ordinary, named) = profile_rebind_fixture(&fixture.path().join("config.toml"), address);
    let client = TranslationClient::with_concurrency(ordinary, 2)
        .unwrap()
        .with_cache_bypass(true);
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(read_http_request(&mut socket)
                .await
                .starts_with("GET /v1/models "));
            respond_json(
                &mut socket,
                r#"{"data":[{"id":"default-model"},{"id":"named-model"}]}"#,
            )
            .await;
        }
    });
    let before = client.preflight_backend().await.unwrap();
    assert_eq!(
        before.runtime.served_model.as_deref(),
        Some("default-model")
    );
    let rebound = client.with_config(named).unwrap();
    assert!(Arc::ptr_eq(
        &rebound.inner.semaphore,
        &client.inner.semaphore
    ));
    assert!(rebound.cache_bypass);
    let after = rebound.preflight_backend().await.unwrap();
    assert_eq!(after.runtime.served_model.as_deref(), Some("named-model"));
    let same_selection = rebound
        .with_config(rebound.inner.config.detached_snapshot())
        .unwrap();
    server.await.unwrap();
    assert_eq!(
        same_selection.preflight_backend().await.unwrap().runtime,
        after.runtime
    );
}

#[tokio::test]
async fn named_strict_preflight_refreshes_expired_success_and_failure() {
    for (models, permitted) in [
        (["named-model", "other"], false),
        (["other", "named-model"], true),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_, config) = profile_rebind_fixture(
            &fixture.path().join("config.toml"),
            listener.local_addr().unwrap(),
        );
        let client = TranslationClient::new(config.clone()).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            let mut models = models.into_iter();
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await;
                let is_probe = request.starts_with("GET /v1/models ");
                captured.lock().unwrap().push(is_probe);
                let reply = if is_probe {
                    serde_json::json!({"data":[{"id":models.next().unwrap()}]})
                } else {
                    assert!(request.starts_with("POST /v1/chat/completions "));
                    serde_json::json!({"model":"named-model","choices":[{
                        "finish_reason":"stop","message":{"content":"fixture result"}
                    }]})
                };
                respond_json(&mut socket, &reply.to_string()).await;
            }
        });

        let old = client.inspect_backend().await.unwrap().runtime;
        assert_eq!(old.is_verified(), !permitted);
        expire_fixture_observation(&client).await;
        let rebound = client.with_config(config.detached_snapshot()).unwrap();
        let result = rebound.translate_with_completion("fixture source").await;
        if permitted {
            assert_eq!(result.unwrap().text, "fixture result");
            assert_eq!(*requests.lock().unwrap(), [true, true, false]);
        } else {
            assert!(matches!(result, Err(ClientError::BackendPreflight(_))));
            assert_eq!(*requests.lock().unwrap(), [true, true]);
        }
        server.abort();
    }
}

// Forward the actual request/socket so the test controls when each reply can arrive.
struct DispatchFixture {
    _dir: tempfile::TempDir,
    config: HotConfig,
    requests: tokio::sync::mpsc::Receiver<(String, TcpStream)>,
    server: tokio::task::JoinHandle<()>,
}

impl DispatchFixture {
    async fn new(specialist: bool, max_retries: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let path = dir.path().join("config.toml");
        let (backend, profile) = if specialist {
            ("llama_cpp", "hy_mt2_7b")
        } else {
            ("openai_compatible", "generic")
        };
        std::fs::write(
            &path,
            format!(
                r#"
[profiles.local.endpoint]
url = "http://{address}/v1"
backend = "{backend}"
profile = "{profile}"
model = "fixture"

[profiles.local.backend]
total_context = 4096
per_request_context = 4096

[profiles.local.translation]
max_output_tokens = 4095
strict_backend_preflight = true
max_retries = {max_retries}
timeout = 90
"#
            ),
        )
        .unwrap();
        let config = HotConfig::named_from_path(path, "local").unwrap();
        let (tx, requests) = tokio::sync::mpsc::channel(8);
        let server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let request = read_http_request(&mut socket).await;
                if tx.send((request, socket)).await.is_err() {
                    break;
                }
            }
        });
        Self {
            _dir: dir,
            config,
            requests,
            server,
        }
    }

    async fn next(&mut self) -> (String, TcpStream) {
        tokio::time::timeout(Duration::from_secs(4), self.requests.recv())
            .await
            .expect("loopback request deadline")
            .expect("loopback listener")
    }

    async fn verify(&mut self, client: &TranslationClient, body: &str) {
        let (report, ()) = tokio::join!(client.preflight_backend(), async {
            let (request, mut socket) = self.next().await;
            assert!(request.starts_with("GET "));
            respond_json(&mut socket, body).await;
        });
        assert!(report.unwrap().runtime.is_verified());
    }
}

impl Drop for DispatchFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

const FIXTURE_MODELS: &str = r#"{"data":[{"id":"fixture"}]}"#;
const OTHER_MODELS: &str = r#"{"data":[{"id":"other"}]}"#;
const FIXTURE_COMPLETION: &str = r#"{"model":"fixture","choices":[{"finish_reason":"stop","message":{"content":"fixture reply"}}]}"#;

async fn expire_fixture_observation(client: &TranslationClient) {
    // Age wall-clock evidence while keeping the monotonic refresh slot young.
    let mut latest = client
        .inner
        .config
        .live_named_observation()
        .unwrap()
        .lock()
        .await;
    latest.as_mut().unwrap().runtime.observed_at_unix_secs =
        unix_timestamp_secs() - BACKEND_PREFLIGHT_TTL.as_secs();
}

#[tokio::test]
async fn named_strict_independent_clients_honor_the_latest_failed_preflight() {
    let mut fixture = DispatchFixture::new(false, 0).await;
    let first = TranslationClient::new(fixture.config.clone()).unwrap();
    let (initial, ()) = tokio::join!(first.inspect_backend(), async {
        let (request, mut socket) = fixture.next().await;
        assert!(request.starts_with("GET /v1/models "), "{request}");
        respond_json(&mut socket, FIXTURE_MODELS).await;
    });
    assert!(initial.unwrap().runtime.is_verified());

    let detached = fixture.config.detached_snapshot();
    let provenance = detached.detached_snapshot();
    let second = TranslationClient::new(fixture.config.clone()).unwrap();
    let (failed, ()) = tokio::join!(second.refresh_backend_preflight(), async {
        let (request, mut socket) = fixture.next().await;
        assert!(request.starts_with("GET /v1/models "), "{request}");
        respond_json(&mut socket, OTHER_MODELS).await;
    });
    assert!(matches!(failed, Err(ClientError::BackendPreflight(_))));

    for client in [first, TranslationClient::new(detached).unwrap()] {
        tokio::select! {
            result = client.translate_with_completion("fixture source") => {
                assert!(matches!(result, Err(ClientError::BackendPreflight(_))), "{result:?}");
            }
            (request, _) = fixture.next() => panic!("unexpected request after failed preflight: {request}"),
        }
    }
    assert!(fixture.requests.try_recv().is_err());
    assert!(!fixture.config.backend_runtime_info().unwrap().is_verified());
    // The authority refuses live dispatch without retroactively changing untouched copies.
    assert!(provenance.backend_runtime_info().unwrap().is_verified());
}

#[tokio::test]
async fn named_strict_completion_rechecks_after_semaphore_queue() {
    let mut fixture = DispatchFixture::new(false, 0).await;
    let client = TranslationClient::with_concurrency(fixture.config.clone(), 1).unwrap();
    fixture.verify(&client, FIXTURE_MODELS).await;
    let first = client.clone();
    let first = tokio::spawn(async move { first.translate("first").await });
    let (request, mut held_post) = fixture.next().await;
    assert!(request.starts_with("POST "));
    let mut queued = std::pin::pin!(client.translate("queued"));
    std::future::poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;

    expire_fixture_observation(&client).await;
    respond_json(&mut held_post, FIXTURE_COMPLETION).await;
    assert_eq!(first.await.unwrap().unwrap(), "fixture reply");

    let (queued, probed) = tokio::join!(queued, async {
        let (request, mut socket) = fixture.next().await;
        let probed = request.starts_with("GET /v1/models ");
        respond_json(
            &mut socket,
            if probed {
                OTHER_MODELS
            } else {
                FIXTURE_COMPLETION
            },
        )
        .await;
        probed
    });
    assert!(
        probed,
        "queued completion sent a POST with expired evidence: {queued:?}"
    );
    assert!(matches!(queued, Err(ClientError::BackendPreflight(_))));
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn named_strict_refresh_cannot_readmit_old_cache_while_probe_is_pending() {
    let mut fixture = DispatchFixture::new(false, 0).await;
    let client = TranslationClient::with_concurrency(fixture.config.clone(), 2).unwrap();
    fixture.verify(&client, FIXTURE_MODELS).await;
    expire_fixture_observation(&client).await;

    let refresh = client.clone();
    let refresh = tokio::spawn(async move { refresh.translate("refresh").await });
    let (request, mut held_probe) = fixture.next().await;
    assert!(request.starts_with("GET /v1/models "));
    let mut competing = std::pin::pin!(client.translate("competing"));
    std::future::poll_fn(|cx| {
        assert!(competing.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    respond_json(&mut held_probe, OTHER_MODELS).await;
    assert!(matches!(
        refresh.await.unwrap(),
        Err(ClientError::BackendPreflight(_))
    ));
    tokio::select! {
        result = competing => assert!(matches!(result, Err(ClientError::BackendPreflight(_))), "{result:?}"),
        (_, _) = fixture.next() => panic!("a competing dispatch escaped the in-flight strict probe"),
    }
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn named_strict_retry_rechecks_after_retryable_http_status() {
    let mut fixture = DispatchFixture::new(false, 1).await;
    let client = TranslationClient::new(fixture.config.clone()).unwrap();
    fixture.verify(&client, FIXTURE_MODELS).await;
    let sending = client.clone();
    let sending = tokio::spawn(async move { sending.translate("retry").await });
    let (first, mut socket) = fixture.next().await;
    assert!(first.starts_with("POST "));
    expire_fixture_observation(&client).await;
    socket
        .write_all(b"HTTP/1.1 503 Retry\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let (next, mut socket) = fixture.next().await;
    let probed = next.starts_with("GET /v1/models ");
    respond_json(
        &mut socket,
        if probed {
            OTHER_MODELS
        } else {
            FIXTURE_COMPLETION
        },
    )
    .await;
    let result = sending.await.unwrap();
    assert!(
        probed,
        "HTTP retry sent a POST with expired evidence: {result:?}"
    );
    assert!(matches!(result, Err(ClientError::BackendPreflight(_))));
}

#[tokio::test]
async fn named_strict_stream_recovery_rechecks_after_interrupted_body() {
    use tokio_stream::StreamExt as _;

    let mut fixture = DispatchFixture::new(true, 1).await;
    let client = TranslationClient::new(fixture.config.clone()).unwrap();
    fixture.verify(&client, FIXTURE_PROPS_100).await;
    let sending = client.clone();
    let sending = tokio::spawn(async move {
        let mut events = sending
            .translate_stream_with_recovery("fixture source")
            .await?;
        while let Some(event) = events.next().await {
            event?;
        }
        Ok::<_, ClientError>(())
    });
    let (request, mut socket) = fixture.next().await;
    assert!(request.starts_with("POST "));
    assert!(request.contains(r#""stream":true"#), "{request}");
    expire_fixture_observation(&client).await;
    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 300\r\nConnection: close\r\n\r\ndata: ").await.unwrap();
    socket.shutdown().await.unwrap();

    let (request, mut socket) = fixture.next().await;
    assert!(request.starts_with("GET /props "), "{request}");
    respond_json(
        &mut socket,
        r#"{"model_alias":"other","n_ctx":4096,"n_ctx_per_seq":4096}"#,
    )
    .await;
    assert!(matches!(
        sending.await.unwrap(),
        Err(ClientError::BackendPreflight(_))
    ));
    assert!(fixture.requests.try_recv().is_err());
}

const FIXTURE_PROPS_100: &str = r#"{"model_alias":"fixture","n_ctx":4096,"n_ctx_per_seq":4096,"default_generation_settings":{"n_predict":100}}"#;
const FIXTURE_PROPS_4095: &str = r#"{"model_alias":"fixture","n_ctx":4096,"n_ctx_per_seq":4096,"default_generation_settings":{"n_predict":4095}}"#;

#[tokio::test]
async fn named_strict_admitted_scope_rejects_changed_generation_cap() {
    for changed in [true, false] {
        let mut fixture = DispatchFixture::new(true, 0).await;
        let client = TranslationClient::new(fixture.config.clone()).unwrap();
        fixture.verify(&client, FIXTURE_PROPS_100).await;
        let planned = client.clone().pin_named_runtime().unwrap();
        let canonical = planned.request_bytes("retry", true).unwrap();
        let initial = planned.clone();
        let initial = tokio::spawn(async move { initial.translate_with_completion("first").await });
        let (request, mut socket) = fixture.next().await;
        assert!(request.starts_with("POST "));
        assert!(request.contains(r#""max_tokens":100"#), "{request}");
        respond_json(
            &mut socket,
            r#"{"choices":[{"finish_reason":"length","message":{"content":"partial"}}]}"#,
        )
        .await;
        assert_eq!(
            initial.await.unwrap().unwrap().termination,
            CompletionTermination::Length
        );

        expire_fixture_observation(&planned).await;
        let retry = planned.with_cache_bypass(true);
        let retry = tokio::spawn(async move { retry.translate_with_completion("retry").await });
        let (request, mut socket) = fixture.next().await;
        assert!(request.starts_with("GET /props "));
        respond_json(
            &mut socket,
            if changed {
                FIXTURE_PROPS_4095
            } else {
                FIXTURE_PROPS_100
            },
        )
        .await;
        let result = if changed {
            tokio::select! {
                result = retry => result.unwrap(),
                (request, _) = fixture.next() => panic!("changed scope dispatched: {request}"),
            }
        } else {
            let (request, mut socket) = fixture.next().await;
            assert!(request.starts_with("POST "));
            assert!(request.contains(r#""max_tokens":100"#), "{request}");
            respond_json(&mut socket, FIXTURE_COMPLETION).await;
            retry.await.unwrap()
        };
        assert_eq!(planned.request_bytes("retry", true).unwrap(), canonical);
        if changed {
            assert!(
                matches!(result, Err(ClientError::NamedRuntimeChanged)),
                "{result:?}"
            );
            let next = client
                .with_config(fixture.config.detached_snapshot())
                .unwrap();
            next.enforce_named_strict_preflight().await.unwrap();
            let next = next.pin_named_runtime().unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&next.request_bytes("new", true).unwrap()).unwrap();
            assert_eq!(body["max_tokens"], 4095);
        } else {
            assert_eq!(result.unwrap().text, "fixture reply");
        }
    }
}

async fn respond(listener: TcpListener, bodies: Vec<&'static str>) {
    for body in bodies {
        let (mut socket, _) = listener.accept().await.expect("accept props request");
        let mut request = [0_u8; 1024];
        let count = socket.read(&mut request).await.expect("read props request");
        let request = std::str::from_utf8(&request[..count]).expect("utf-8 request");
        assert!(request.starts_with("GET /props HTTP/1.1"));
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .expect("write props response");
    }
}

async fn read_http_request(socket: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        let count = socket.read(&mut chunk).await.expect("read request");
        assert!(count > 0, "request ended before headers");
        request.extend_from_slice(&chunk[..count]);
        if let Some(pos) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = std::str::from_utf8(&request[..header_end]).expect("UTF-8 headers");
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .or_else(|| line.strip_prefix("Content-Length:"))
        })
        .map(str::trim)
        .map(|value| value.parse::<usize>().expect("valid content length"))
        .unwrap_or(0);
    while request.len() < header_end + content_length {
        let count = socket.read(&mut chunk).await.expect("read request body");
        assert!(count > 0, "request ended before body");
        request.extend_from_slice(&chunk[..count]);
    }
    String::from_utf8(request).expect("UTF-8 request")
}

async fn respond_json(socket: &mut TcpStream, body: &str) {
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .expect("write JSON response");
}

#[tokio::test]
async fn hy_mt3_rejects_unpinned_llama_template_and_never_suppresses_end_tokens() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let original = config_for(&endpoint, false);
    let config_source = std::fs::read_to_string(original.path()).unwrap();
    std::fs::write(
        original.path(),
        config_source.replace("[endpoint]", "[endpoint]\nprofile = \"hy_mt3_7b\""),
    )
    .unwrap();
    let config = HotConfig::from_path(original.path()).unwrap();
    let client = TranslationClient::new(config.clone()).unwrap();
    let server = tokio::spawn(respond(
        listener,
        vec![r#"{"model_alias":"served-model","chat_template":"<|eos|>","eos_token":"<|eos|>"}"#],
    ));

    let report = client.refresh_backend_preflight().await.unwrap();
    assert_eq!(
        report.runtime.verification_status,
        BackendVerificationStatus::Unverified
    );
    assert!(report
        .runtime
        .verification_message
        .unwrap()
        .contains("pinned profile"));
    server.await.unwrap();

    for end_token in [127_960, 127_967] {
        let mut runtime = BackendRuntimeInfo::unverified(GenerationBackend::LlamaCpp, 0, "");
        runtime.false_eos_token_id = Some(end_token);
        config.set_backend_runtime_info(runtime);
        let body: serde_json::Value =
            serde_json::from_slice(&client.request_bytes("hello", false).unwrap()).unwrap();
        assert!(body.get("logit_bias").is_none());
    }
}

async fn respond_eos_sequence(
    listener: TcpListener,
    eos_token: &'static str,
    expected_false_eos_token_id: Option<u32>,
) {
    let (mut socket, _) = listener.accept().await.expect("accept props request");
    let request = read_http_request(&mut socket).await;
    assert!(request.starts_with("GET /props HTTP/1.1"));
    respond_json(
        &mut socket,
        &format!(
            r#"{{"model_alias":"served-model","n_ctx":16384,"n_ctx_per_seq":16384,"eos_token":"{eos_token}","chat_template":"<|eos|>"}}"#
        ),
    )
    .await;

    if let Some(token_id) = expected_false_eos_token_id {
        let (mut socket, _) = listener.accept().await.expect("accept tokenize request");
        let request = read_http_request(&mut socket).await;
        assert!(request.starts_with("POST /tokenize HTTP/1.1"));
        let (_, body) = request.split_once("\r\n\r\n").expect("request body");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).expect("tokenize JSON"),
            serde_json::json!({"content": eos_token}),
        );
        respond_json(
            &mut socket,
            &serde_json::json!({"tokens": [token_id]}).to_string(),
        )
        .await;
    }

    let (mut socket, _) = listener.accept().await.expect("accept completion request");
    let request = read_http_request(&mut socket).await;
    assert!(request.starts_with("POST /v1/chat/completions HTTP/1.1"));
    let (_, body) = request.split_once("\r\n\r\n").expect("request body");
    let payload: serde_json::Value = serde_json::from_str(body).expect("completion JSON");
    match expected_false_eos_token_id {
        Some(token_id) => assert_eq!(
            payload["logit_bias"],
            serde_json::json!({token_id.to_string(): -100}),
        ),
        None => assert!(
            payload.get("logit_bias").is_none(),
            "a normal chat-control EOS must not be biased"
        ),
    }
    respond_json(
        &mut socket,
        r#"{"choices":[{"finish_reason":"stop","message":{"content":"translated"}}]}"#,
    )
    .await;
}

#[tokio::test]
async fn unavailable_preflight_is_unverified_and_uses_conservative_context() {
    let config = config_for("http://127.0.0.1:1/v1", false);
    let client = TranslationClient::new(config.clone()).expect("client");

    let report = client.preflight_backend().await.expect("normal preflight");

    assert_eq!(
        report.runtime.verification_status,
        BackendVerificationStatus::Unverified
    );
    assert!(!report.warnings.is_empty());
    assert_eq!(config.resolved_per_request_context(), 4_096);
    assert!(!config
        .inference_fingerprint("default", "")
        .expect("fingerprint")
        .is_cache_verified());
}

#[tokio::test]
async fn malformed_props_fail_open_without_claiming_service_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond(listener, vec![r#"{"n_ctx":"wrong"}"#]));
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config).expect("client");

    let report = client.preflight_backend().await.expect("normal preflight");

    server.await.expect("server task");
    assert_eq!(
        report.runtime.verification_status,
        BackendVerificationStatus::Unverified
    );
    assert_eq!(report.runtime.total_context, None);
    assert!(report.warnings.join(" ").contains("malformed"));
}

#[tokio::test]
async fn strict_preflight_refuses_material_context_mismatch_before_translation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond(
        listener,
        vec![r#"{"model_alias":"served-model","n_ctx":8192,"n_ctx_per_seq":4096}"#],
    ));
    let config = config_for(&format!("http://{address}/v1"), true);
    let client = TranslationClient::new(config).expect("client");

    let error = client
        .preflight_backend()
        .await
        .expect_err("strict preflight must reject context mismatch");

    server.await.expect("server task");
    assert!(error.to_string().contains("strict backend preflight"));
}

#[tokio::test]
async fn named_specialist_preflight_uses_same_sampler_criteria_for_recorded_runtime() {
    for (response, mismatch) in [
        (
            r#"{"model_alias":"served-model","n_ctx":16384,"n_ctx_per_seq":16384}"#,
            false,
        ),
        (
            r#"{"model_alias":"served-model","n_ctx":16384,"n_ctx_per_seq":16384,"default_generation_settings":{"params":{"repetition_penalty":1.05}}}"#,
            true,
        ),
    ] {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("config.toml");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        std::fs::write(
            &path,
            format!(
                r#"
[profiles.local.endpoint]
url = "http://{address}/v1"
backend = "llama_cpp"
model = "served-model"
profile = "hy_mt2_7b"

[profiles.local.backend]
total_context = 16384

[profiles.local.translation]
strict_backend_preflight = true
max_retries = 0
"#
            ),
        )
        .unwrap();
        let config = HotConfig::named_from_path(path, "local").unwrap();
        let client = TranslationClient::new(config.clone()).unwrap();
        let server = tokio::spawn(respond(listener, vec![response, response]));
        let fresh = client.preflight_backend().await;
        let inspected = client.inspect_backend().await.unwrap();
        server.await.unwrap();
        assert!(inspected.runtime.is_verified());
        assert!(!inspected.runtime.sampler_defaults.is_complete());
        assert!(!config
            .inference_fingerprint("default", "")
            .unwrap()
            .is_cache_verified());
        let rebound = TranslationClient::new(config.detached_snapshot()).unwrap();
        let recorded = rebound.enforce_named_strict_preflight().await;
        if mismatch {
            let Err(ClientError::BackendPreflight(fresh_reason)) = fresh else {
                panic!("fresh preflight must reject a sampler wire-key mismatch");
            };
            assert!(
                fresh_reason.contains("sampler wire-key mismatch"),
                "{fresh_reason}"
            );
            assert!(
                matches!(recorded, Err(ClientError::BackendPreflight(reason)) if reason == fresh_reason)
            );
        } else {
            assert!(fresh.unwrap().warnings.is_empty());
            assert!(inspected.warnings.is_empty());
            assert!(recorded.unwrap());
        }
    }
}

#[tokio::test]
async fn preflight_reports_profile_model_mismatch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond(
        listener,
        vec![
            r#"{"model_alias":"different-model","n_ctx":16384,"n_ctx_per_seq":16384,"default_generation_settings":{"repetition_penalty":1.0}}"#,
        ],
    ));
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config).expect("client");

    let report = client.preflight_backend().await.expect("normal preflight");

    server.await.expect("server task");
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("profile/model mismatch")));
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("sampler wire-key mismatch")));
    assert!(
        report
            .warnings
            .iter()
            .all(|warning| !warning.contains("unexpected sampler state")),
        "incomplete service-owned sampler defaults are diagnostic-only, not preflight warnings: {:?}",
        report.warnings
    );
}

#[tokio::test]
async fn false_ascii_eos_is_tokenized_and_suppressed_in_llama_payload() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond_eos_sequence(listener, "$", Some(3)));
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config.clone()).expect("client");

    let report = client.preflight_backend().await.expect("preflight");
    assert_eq!(report.runtime.false_eos_token.as_deref(), Some("$"));
    assert_eq!(report.runtime.false_eos_token_id, Some(3));
    assert_eq!(
        client
            .translate("translate this")
            .await
            .expect("translation"),
        "translated"
    );

    server.await.expect("server task");
}

#[tokio::test]
async fn chat_control_eos_does_not_add_llama_logit_bias() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond_eos_sequence(listener, "<|eos|>", None));
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config).expect("client");

    client.preflight_backend().await.expect("preflight");
    assert_eq!(
        client
            .translate("translate this")
            .await
            .expect("translation"),
        "translated"
    );

    server.await.expect("server task");
}

#[tokio::test]
async fn forced_refresh_replaces_runtime_info_after_server_restart() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond(
        listener,
        vec![
            r#"{"build_info":"before","model_alias":"served-model","n_ctx":8192,"n_ctx_per_seq":8192}"#,
            r#"{"build_info":"after","model_alias":"replacement-model","n_ctx":4096,"n_ctx_per_seq":4096}"#,
        ],
    ));
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config.clone()).expect("client");

    let before = client.preflight_backend().await.expect("first preflight");
    let after = client
        .refresh_backend_preflight()
        .await
        .expect("forced refresh");

    server.await.expect("server task");
    assert_ne!(
        before.runtime.server_identity,
        after.runtime.server_identity
    );
    assert_eq!(
        after.runtime.served_model.as_deref(),
        Some("replacement-model")
    );
    assert_eq!(config.resolved_per_request_context(), 4_096);
}

#[tokio::test]
async fn live_reload_invalidates_preflight_ttl_even_at_the_same_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(respond(
        listener,
        vec![
            r#"{"build_info":"before","model_alias":"served-model","n_ctx":8192,"n_ctx_per_seq":8192}"#,
            r#"{"build_info":"after","model_alias":"served-model","n_ctx":4096,"n_ctx_per_seq":4096}"#,
        ],
    ));
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config.clone()).expect("client");
    let before = client.preflight_backend().await.expect("first preflight");
    let changed = std::fs::read_to_string(config.path())
        .unwrap()
        .replace("model = \"served-model\"", "model = \"next-model\"");
    std::fs::write(config.path(), changed).unwrap();
    std::fs::File::open(config.path())
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + Duration::from_secs(2)),
        )
        .unwrap();
    assert!(config.maybe_reload().unwrap());
    let after = client.preflight_backend().await.expect("second preflight");
    server.abort();
    assert_ne!(
        before.runtime.server_identity,
        after.runtime.server_identity
    );
    assert_eq!(after.runtime.per_slot_context, Some(4096));
}

#[tokio::test]
async fn historical_planning_keeps_limits_without_fresh_verification() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept props");
        let request = read_http_request(&mut socket).await;
        assert!(request.starts_with("GET /props HTTP/1.1"));
        let body = r#"{"model_alias":"served-model","n_ctx":16384,"n_ctx_per_seq":8192,"default_generation_settings":{"n_predict":512}}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Hymt-Planning: historical\r\nX-Hymt-Observed-At: 77\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.expect("write historical props");
    });
    let config = config_for(&format!("http://{address}/v1"), false);
    let client = TranslationClient::new(config.clone()).expect("client");
    let report = client
        .preflight_backend()
        .await
        .expect("historical planning");
    assert_eq!(
        serde_json::to_value(report.runtime.verification_status).expect("status"),
        "historical"
    );
    assert_eq!(report.runtime.observed_at_unix_secs, 77);
    assert!(!report.runtime.is_verified());
    assert_eq!(config.resolved_per_request_context(), 8192);
    assert_eq!(config.resolved_max_output_tokens(), 512);
    assert!(report
        .warnings
        .iter()
        .any(|warning| warning.contains("historical")));
    server.await.expect("server task");
}

#[test]
fn historical_provenance_rejects_missing_duplicate_and_future_timestamps() {
    use reqwest::header::{HeaderMap, HeaderValue};
    let mut headers = HeaderMap::new();
    assert_eq!(historical_observation(&headers, 100), Ok(None));
    headers.insert("x-hymt-planning", HeaderValue::from_static("historical"));
    assert!(historical_observation(&headers, 100).is_err());
    headers.insert("x-hymt-observed-at", HeaderValue::from_static("101"));
    assert!(historical_observation(&headers, 100).is_err());
    headers.insert("x-hymt-observed-at", HeaderValue::from_static("77"));
    assert_eq!(historical_observation(&headers, 100), Ok(Some(77)));
    headers.append("x-hymt-observed-at", HeaderValue::from_static("77"));
    assert!(historical_observation(&headers, 100).is_err());
}

#[tokio::test]
async fn historical_planning_without_required_token_evidence_is_unverified() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind server");
    let address = listener.local_addr().expect("listener address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept props");
        read_http_request(&mut socket).await;
        let body = r#"{"model_alias":"served-model","n_ctx":16384,"eos_token":".","chat_template":"<|eos|>"}"#;
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Hymt-Planning: historical\r\nX-Hymt-Observed-At: 77\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.expect("write props");
        let (mut socket, _) = listener.accept().await.expect("accept tokenize");
        assert!(read_http_request(&mut socket)
            .await
            .starts_with("POST /tokenize "));
        socket
            .write_all(
                b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write unavailable");
    });
    let client =
        TranslationClient::new(config_for(&format!("http://{address}/v1"), false)).expect("client");
    let report = client
        .preflight_backend()
        .await
        .expect("ordinary preflight");
    assert_eq!(
        report.runtime.verification_status,
        BackendVerificationStatus::Unverified
    );
    assert!(report
        .runtime
        .verification_message
        .expect("reason")
        .contains("tokenization"));
    server.await.expect("server task");
}

#[test]
fn strict_preflight_still_rejects_historical_planning() {
    let config = config_for("http://127.0.0.1:1/v1", true);
    let client = TranslationClient::new(config).expect("client");
    let mut runtime = BackendRuntimeInfo::from_llama_cpp_props(
        &serde_json::json!({"model_alias":"served-model","n_ctx":16384}),
        77,
    )
    .expect("runtime");
    runtime.verification_status = BackendVerificationStatus::Historical;
    assert!(matches!(
        client.backend_preflight_report(runtime, Vec::new(), true),
        Err(ClientError::BackendPreflight(_))
    ));
}
