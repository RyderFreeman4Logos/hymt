use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;

struct TestHome(PathBuf);

impl TestHome {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "hymt-stdin-markdown-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if !std::thread::panicking() {
                panic!("remove test home: {error}");
            }
        }
    }
}

#[derive(Debug, Default)]
struct ProviderProgress {
    phase: &'static str,
    received_body: usize,
    declared_body: Option<usize>,
}

#[derive(Default)]
struct OutputCapture {
    stdout_bytes: usize,
    stderr_tail: Vec<u8>,
}

fn report_fixture_deadline(details: std::fmt::Arguments<'_>) {
    // Bypass libtest capture so the snapshot survives a stuck cleanup.
    let _ = writeln!(std::io::stderr().lock(), "{details}");
}

async fn read_fixture_request(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    progress: &Mutex<ProviderProgress>,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    const LIMIT: usize = 8192;
    let invalid = |message| Error::new(ErrorKind::InvalidData, message);
    *progress.lock().unwrap() = ProviderProgress {
        phase: "header",
        ..ProviderProgress::default()
    };
    let mut request = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
        let remaining = LIMIT - request.len();
        if remaining == 0 {
            return Err(invalid("fixture header exceeds limit"));
        }
        let count = reader.read(&mut chunk[..remaining.min(1024)]).await?;
        if count == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "incomplete fixture header",
            ));
        }
        request.extend_from_slice(&chunk[..count]);
    };
    let header = std::str::from_utf8(&request[..header_end - 4])
        .map_err(|_| invalid("invalid fixture header encoding"))?;
    let mut lines = header.split("\r\n");
    let post = match lines.next() {
        Some("GET /v1/models HTTP/1.1") => false,
        Some("POST /v1/chat/completions HTTP/1.1") => true,
        _ => return Err(invalid("unsupported fixture request")),
    };
    let mut length = None;
    let mut json = false;
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("malformed fixture header"))?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(invalid("unsupported fixture framing"));
        }
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some()
                || value.is_empty()
                || !value.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(invalid("invalid fixture content length"));
            }
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| invalid("invalid fixture content length"))?,
            );
        }
        if name.eq_ignore_ascii_case("content-type") {
            json = value
                .split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
        }
    }
    let declared = match (post, length) {
        (true, Some(length)) if json && length > 0 => length,
        (false, None | Some(0)) => 0,
        _ => return Err(invalid("unsupported fixture body")),
    };
    {
        let mut state = progress.lock().unwrap();
        state.phase = "body";
        state.declared_body = Some(declared);
        state.received_body = request.len() - header_end;
    }
    let total = header_end
        .checked_add(declared)
        .filter(|total| *total <= LIMIT)
        .ok_or_else(|| invalid("fixture request exceeds limit"))?;
    if request.len() > total {
        return Err(invalid("unexpected fixture body bytes"));
    }
    while request.len() < total {
        let count = reader
            .read(&mut chunk[..(total - request.len()).min(1024)])
            .await?;
        if count == 0 {
            return Err(Error::new(
                ErrorKind::UnexpectedEof,
                "incomplete fixture body",
            ));
        }
        request.extend_from_slice(&chunk[..count]);
        progress.lock().unwrap().received_body = request.len() - header_end;
    }
    Ok(request)
}

#[tokio::test]
async fn fixture_reader_rejects_truncated_declared_body() {
    let mut reader = &b"POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 4\r\nContent-Type: application/json\r\n\r\n"[..];
    let progress = Mutex::default();
    let error = read_fixture_request(&mut reader, &progress)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    let progress = progress.lock().unwrap();
    assert_eq!(
        (progress.received_body, progress.declared_body),
        (0, Some(4))
    );
}

#[tokio::test]
async fn fixture_reader_consumes_fragmented_declared_body() {
    let headers = &b"POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 4\r\nContent-Type: application/json\r\n\r\n"[..];
    let mut reader = headers.chain(&b"null"[..]);
    let progress = Mutex::default();
    let request = read_fixture_request(&mut reader, &progress).await.unwrap();
    assert_eq!(&request[headers.len()..], b"null");
    let progress = progress.lock().unwrap();
    assert_eq!(
        (progress.received_body, progress.declared_body),
        (4, Some(4))
    );
}

#[tokio::test]
async fn fixture_reader_rejects_malformed_and_excessive_framing() {
    for fields in [
        "Content-Length: nope\r\n",
        "Content-Length: 4\r\nContent-Length: 4\r\n",
        "Content-Length: 4\r\nTransfer-Encoding: chunked\r\n",
        "Content-Length: 8192\r\n",
        "Content-Length: 999999999999999999999999999999\r\n",
    ] {
        let input = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nContent-Type: application/json\r\n{fields}\r\n"
        );
        let error = read_fixture_request(&mut input.as_bytes(), &Mutex::default())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
    let mut get = &b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\n\r\n"[..];
    assert!(read_fixture_request(&mut get, &Mutex::default())
        .await
        .is_ok());
}

#[tokio::test]
async fn redirected_stdin_publishes_model_content_and_handles_transport_failures() {
    let source = "Usage: run the translator. Options: read the guide before continuing.\n\nThe property name is ordinary prose and should remain ordinary prose after translation.";
    let first = "用法：运行翻译程序。选项：继续之前阅读说明。";
    let changed =
        "属性 `[name](https://example.test)` 是普通文字，翻译之后 `property` 仍应保持普通文字。";
    let decorated = "属性 `name` 是普通文字，翻译之后 `property` 仍应保持普通文字。";
    let valid = "属性名称是普通文字，翻译之后仍应保持普通文字。";
    for case in 0..6 {
        let completed = matches!(case, 2 | 4 | 5);
        let strict = matches!(case, 3..=5);
        let home = TestHome::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&requests);
        let reply = if case == 0 { valid } else { changed }.to_owned();
        let first_reply = match case {
            2 => decorated,
            5 => "",
            _ => changed,
        };
        std::fs::create_dir_all(home.0.join(".config/hymt")).unwrap();
        std::fs::write(
            home.0.join(".config/hymt/config.toml"),
            format!(
                "[endpoint]\nurl = \"http://{address}/v1\"\nbackend = \"openai_compatible\"\nmodel = \"test-model\"\n\n[translation]\ncontext_window = 512\nmax_output_tokens = 40\nconcurrency = 1\nfirst_chunk_priority = false\ntimeout = 5\n\n[completeness]\nmax_retries = 1\n{}", if strict { "warn_only = false\n" } else { "" }
            ),
        )
        .unwrap();
        let progress = Arc::new(Mutex::new(ProviderProgress::default()));
        let provider_progress = Arc::clone(&progress);
        let provider: tokio::task::JoinHandle<std::io::Result<()>> = tokio::spawn(async move {
            loop {
                provider_progress.lock().unwrap().phase = "accept";
                let (mut socket, _) = listener.accept().await?;
                let request = read_fixture_request(&mut socket, &provider_progress).await?;
                let (content_type, body) = if request.starts_with(b"GET /v1/models ") {
                    (
                        "application/json",
                        serde_json::json!({"data": [{"id": "test-model"}]}).to_string(),
                    )
                } else {
                    assert!(request.starts_with(b"POST /v1/chat/completions "));
                    let attempt = observed.fetch_add(1, Ordering::SeqCst);
                    assert!(attempt < 3);
                    if attempt == 0 {
                        (
                            "text/event-stream",
                            format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                serde_json::json!({"choices": [{"index": 0, "finish_reason": null, "delta": {"content": first}}]})
                            ),
                        )
                    } else {
                        let reason = if completed || (case == 0 && attempt == 2) {
                            "stop"
                        } else {
                            "length"
                        };
                        ("application/json", serde_json::json!({"choices": [{"finish_reason": reason, "message": {"content": if attempt == 1 { first_reply } else { &reply }}}]}).to_string())
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(), body
                );
                provider_progress.lock().unwrap().phase = "write";
                socket.write_all(response.as_bytes()).await?;
            }
        });
        let spawn_result = Command::new(env!("CARGO_BIN_EXE_hymt"))
            .args(["--lang", "zh", "--no-cache"])
            .env("HOME", &home.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawn_result {
            Ok(child) => child,
            Err(error) => {
                provider.abort();
                let _ = provider.await;
                panic!("spawn stdin child failed: {error}");
            }
        };
        let pid = child.id();
        let write_result = child
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .await;
        if let Err(error) = write_result {
            let _ = child.start_kill();
            let reap = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            provider.abort();
            let _ = provider.await;
            reap.expect("failed-write child must be reaped").unwrap();
            panic!("write to stdin child failed: {error}");
        }
        let capture = Arc::new(Mutex::new(OutputCapture::default()));
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let stdout_capture = Arc::clone(&capture);
        let stdout_reader = tokio::spawn(async move {
            let mut bytes = Vec::new();
            let mut chunk = [0; 1024];
            loop {
                let count = stdout.read(&mut chunk).await?;
                if count == 0 {
                    return Ok::<_, std::io::Error>(bytes);
                }
                stdout_capture.lock().unwrap().stdout_bytes += count;
                bytes.extend_from_slice(&chunk[..count]);
            }
        });
        let stderr_capture = Arc::clone(&capture);
        let stderr_reader = tokio::spawn(async move {
            let mut chunk = [0; 1024];
            loop {
                let count = stderr.read(&mut chunk).await?;
                if count == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                let mut capture = stderr_capture.lock().unwrap();
                capture.stderr_tail.extend_from_slice(&chunk[..count]);
                let excess = capture.stderr_tail.len().saturating_sub(1024);
                capture.stderr_tail.drain(..excess);
            }
        });
        let wait_started = Instant::now();
        let diagnostic = |provider: &Result<std::io::Result<()>, tokio::task::JoinError>,
                          wait_elapsed: Duration| {
            let provider = match provider {
                Ok(Ok(())) => "completed".to_owned(),
                Ok(Err(error)) => format!("error kind={:?} message={error}", error.kind()),
                Err(error) if error.is_cancelled() => "intentionally cancelled".to_owned(),
                Err(error) => format!("panic: {error}"),
            };
            let capture = capture.lock().unwrap();
            format!(
                "stdin fixture case={case} pid={pid:?} wait_elapsed={:?} requests={} progress={:?} provider={provider} stdout_bytes={} stderr_tail={:?}",
                wait_elapsed, requests.load(Ordering::SeqCst), progress.lock().unwrap(),
                capture.stdout_bytes, String::from_utf8_lossy(&capture.stderr_tail),
            )
        };
        let status_result = match tokio::time::timeout(Duration::from_secs(20), child.wait()).await
        {
            Ok(result) => result,
            Err(_) => {
                let wait_elapsed = wait_started.elapsed();
                let output = capture
                    .try_lock()
                    .map(|capture| {
                        format!(
                            "stdout_bytes={} stderr_tail={:?}",
                            capture.stdout_bytes,
                            String::from_utf8_lossy(&capture.stderr_tail),
                        )
                    })
                    .unwrap_or_else(|error| format!("output unavailable ({error})"));
                report_fixture_deadline(format_args!(
                    "stdin fixture deadline: case={case} pid={pid:?} wait_elapsed={wait_elapsed:?} requests={} progress={:?} provider_finished={} stdout_finished={} stderr_finished={} {output}",
                    requests.load(Ordering::SeqCst),
                    progress.try_lock().as_deref(),
                    provider.is_finished(),
                    stdout_reader.is_finished(),
                    stderr_reader.is_finished(),
                ));
                let kill = child.start_kill();
                let reap = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                stdout_reader.abort();
                stderr_reader.abort();
                let stdout_result = stdout_reader
                    .await
                    .map(|result| result.map(|bytes| bytes.len()));
                let stderr_result = stderr_reader.await;
                provider.abort();
                let provider_result = provider.await;
                eprintln!(
                    "stdin fixture cleanup: kill={kill:?} reap={reap:?} stdout={stdout_result:?} stderr={stderr_result:?} provider={provider_result:?}"
                );
                kill.expect("timed-out child must be killed");
                reap.expect("timed-out child must be reaped").unwrap();
                panic!("stdin translation timed out");
            }
        };
        let wait_elapsed = wait_started.elapsed();
        if let Err(error) = &status_result {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            stdout_reader.abort();
            stderr_reader.abort();
            let _ = stdout_reader.await;
            let _ = stderr_reader.await;
            provider.abort();
            let provider_result = provider.await;
            eprintln!("{}", diagnostic(&provider_result, wait_elapsed));
            panic!("wait for stdin child failed: {error}");
        }
        let stdout_result = stdout_reader.await;
        let stderr_result = stderr_reader.await;
        provider.abort();
        let provider_result = provider.await;
        let diagnostic = diagnostic(&provider_result, wait_elapsed);
        let status = status_result.unwrap();
        let stdout = stdout_result.expect(&diagnostic).expect(&diagnostic);
        stderr_result.expect(&diagnostic).expect(&diagnostic);
        assert!(
            matches!(provider_result, Ok(Ok(())))
                || provider_result
                    .as_ref()
                    .is_err_and(|error| error.is_cancelled()),
            "{diagnostic}"
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            if completed { 2 } else { 3 },
            "{diagnostic}"
        );
        if completed || case == 0 {
            assert!(status.success(), "{diagnostic}");
            let stdout = String::from_utf8(stdout).unwrap();
            let expected = if completed { first_reply } else { valid };
            let mut expected = format!("{first}\n\n{expected}");
            if !expected.ends_with('\n') {
                expected.push('\n');
            }
            assert_eq!(stdout, expected, "{diagnostic}");
        } else if !strict {
            assert!(status.success(), "{diagnostic}");
            let stdout = String::from_utf8(stdout).unwrap();
            assert!(
                stdout.contains("Untranslated original: paragraph 2"),
                "{diagnostic}"
            );
            assert!(stdout.contains(first), "{diagnostic}");
            assert!(
                stdout
                    .strip_suffix('\n')
                    .unwrap_or(&stdout)
                    .ends_with(source.split_once("\n\n").unwrap().1),
                "{diagnostic}"
            );
            assert!(!stdout.contains(changed), "{diagnostic}");
        } else {
            assert!(!status.success(), "{diagnostic}");
            assert!(stdout.is_empty(), "{diagnostic}");
            assert!(
                !home.0.join(".local/share/hymt/history.db").exists(),
                "{diagnostic}"
            );
        }
    }
}

async fn read_fixture_prefix(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    prefix: &mut [u8],
    received: &mut usize,
) -> std::io::Result<()> {
    while *received < prefix.len() {
        let count = reader.read(&mut prefix[*received..]).await?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "incomplete tee prefix",
            ));
        }
        *received += count;
    }
    Ok(())
}

#[tokio::test]
async fn tee_prefix_keeps_partial_bytes_when_observation_is_cancelled() {
    let (mut reader, mut writer) = tokio::io::duplex(16);
    let mut prefix = [0; 4];
    let mut received = 0;
    for expected in [b"".as_slice(), b"FIR".as_slice()] {
        writer.write_all(expected).await.unwrap();
        tokio::select! {
            biased;
            result = read_fixture_prefix(&mut reader, &mut prefix, &mut received) => {
                panic!("short prefix with an open writer must still be pending: {result:?}");
            }
            () = std::future::ready(()) => {}
        }
        assert_eq!(&prefix[..received], expected);
    }
    drop(writer);
    let error = read_fixture_prefix(&mut reader, &mut prefix, &mut received)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    assert_eq!(&prefix[..received], b"FIR");
}

#[tokio::test]
async fn default_stream_reaches_tee_before_later_paragraph_completes() {
    const FIRST_REPLY: &str = "FIRST_REPLY";
    for from_file in [false, true] {
        let home = TestHome::new();
        let source = "First source paragraph.\n\nSecond source paragraph.";
        let input = home.0.join("input.md");
        std::fs::write(&input, source).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        std::fs::create_dir_all(home.0.join(".config/hymt")).unwrap();
        std::fs::write(home.0.join(".config/hymt/config.toml"), format!(
            "[endpoint]\nurl=\"http://{address}/v1\"\nbackend=\"openai_compatible\"\nmodel=\"test-model\"\n[translation]\ncontext_window=8192\nmax_output_tokens=1024\nconcurrency=2\ntimeout=20\nmax_retries=0\n[cache]\nenabled=false\n"
        )).unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let second_request_seen = Arc::new(AtomicBool::new(false));
        let provider = tokio::spawn({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let second_request_seen = Arc::clone(&second_request_seen);
            async move {
                let mut attempt = 0;
                while attempt < 2 {
                    let (mut socket, _) = listener.accept().await?;
                    let request = read_fixture_request(&mut socket, &Mutex::default()).await?;
                    let (kind, body) = if request.starts_with(b"GET /v1/models ") {
                        (
                            "application/json",
                            serde_json::json!({"data":[{"id":"test-model"}]}).to_string(),
                        )
                    } else {
                        attempt += 1;
                        if attempt == 1 {
                            (
                                "text/event-stream",
                                format!(
                                    "data: {}\n\ndata: [DONE]\n\n",
                                    serde_json::json!({"choices":[{"index":0,"delta":{"content":FIRST_REPLY},"finish_reason":"stop"}]})
                                ),
                            )
                        } else {
                            assert_eq!(attempt, 2);
                            second_request_seen.store(true, Ordering::SeqCst);
                            entered.notify_one();
                            release.notified().await;
                            ("application/json", serde_json::json!({"choices":[{"message":{"content":"SECOND_REPLY"},"finish_reason":"stop"}]}).to_string())
                        }
                    };
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
                }
                Ok::<(), std::io::Error>(())
            }
        });
        let mut command = Command::new(env!("CARGO_BIN_EXE_hymt"));
        command.args([
            "--lang",
            "zh",
            "--force-translate-all",
            "--no-progress",
            "-y",
        ]);
        if from_file {
            command.arg(&input);
        }
        let stderr_path = home.0.join("stderr.txt");
        let mut child = command
            .env("HOME", &home.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(&stderr_path).unwrap())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pipe: Stdio = child.stdout.take().unwrap().try_into().unwrap();
        let output = home.0.join("tee.md");
        let mut tee = Command::new("/usr/bin/tee")
            .arg(&output)
            .stdin(pipe)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        if !from_file {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(source.as_bytes())
                .await
                .unwrap();
        } else {
            drop(child.stdin.take());
        }
        let mut stdout = tee.stdout.take().unwrap();
        let mut prefix = [0; FIRST_REPLY.len()];
        let mut received = 0;
        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                async {
                    entered.notified().await;
                    Ok(())
                },
                read_fixture_prefix(&mut stdout, &mut prefix, &mut received),
            )
        })
        .await;
        let reached_tee = matches!(&observed, Ok(Ok(_))) && prefix == FIRST_REPLY.as_bytes();
        if !reached_tee {
            report_fixture_deadline(format_args!(
                "stream fixture observation: from_file={from_file} observation={observed:?} second_request_seen={} prefix_bytes={received} prefix={:?} provider_finished={}",
                second_request_seen.load(Ordering::SeqCst),
                String::from_utf8_lossy(&prefix[..received]),
                provider.is_finished(),
            ));
        }
        release.notify_one();
        let mut rest = Vec::new();
        // Completion includes durable history; use the existing child-wait budget.
        let finished = tokio::time::timeout(Duration::from_secs(20), async {
            stdout.read_to_end(&mut rest).await?;
            let child_status = child.wait().await?;
            let tee_status = tee.wait().await?;
            Ok::<_, std::io::Error>((child_status, tee_status))
        })
        .await;
        if !matches!(&finished, Ok(Ok(_))) {
            report_fixture_deadline(format_args!(
                "stream fixture completion={finished:?}, child={:?}, tee={:?}, provider_finished={}, rest={:?}",
                child.try_wait(),
                tee.try_wait(),
                provider.is_finished(),
                String::from_utf8_lossy(&rest),
            ));
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = tee.kill().await;
            let _ = tee.wait().await;
            eprintln!(
                "stream fixture stderr_after_cleanup={:?}",
                std::fs::read_to_string(&stderr_path),
            );
        }
        provider.abort();
        let _ = provider.await;
        assert!(
            reached_tee,
            "completed paragraph must reach tee while the next response is held open"
        );
        let (child_status, tee_status) = finished.unwrap().unwrap();
        assert!(child_status.success() && tee_status.success());
        let mut all = prefix.to_vec();
        all.extend(rest);
        assert_eq!(all, b"FIRST_REPLY\n\nSECOND_REPLY\n");
        assert_eq!(std::fs::read(output).unwrap(), all);
    }
}

#[tokio::test]
async fn leading_blank_json_preserves_complete_request_and_output() {
    let source = "\n \n{\"message\":\"hello\"}\n";
    let reply = "{\"message\":\"translated\"}";
    for buffered in [true, false] {
        let home = TestHome::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        std::fs::create_dir_all(home.0.join(".config/hymt")).unwrap();
        std::fs::write(home.0.join(".config/hymt/config.toml"), format!(
            "[endpoint]\nurl=\"http://{address}/v1\"\nbackend=\"openai_compatible\"\nmodel=\"test-model\"\n[translation]\ncontext_window=8192\nmax_output_tokens=1024\ntimeout=5\nmax_retries=0\n[cache]\nenabled=false\n"
        )).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let provider = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await?;
                let request = read_fixture_request(&mut socket, &Mutex::default()).await?;
                let (kind, body) = if request.starts_with(b"GET /v1/models ") {
                    (
                        "application/json",
                        serde_json::json!({"data":[{"id":"test-model"}]}).to_string(),
                    )
                } else {
                    let offset = request
                        .windows(4)
                        .position(|bytes| bytes == b"\r\n\r\n")
                        .unwrap()
                        + 4;
                    let payload: serde_json::Value =
                        serde_json::from_slice(&request[offset..]).unwrap();
                    let streaming = payload["stream"].as_bool().unwrap_or(false);
                    captured.lock().unwrap().push(payload);
                    if streaming {
                        (
                            "text/event-stream",
                            format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                serde_json::json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}]})
                            ),
                        )
                    } else {
                        ("application/json", serde_json::json!({"choices":[{"index":0,"message":{"content":reply},"finish_reason":"stop"}]}).to_string())
                    }
                };
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
                if request.starts_with(b"POST /v1/chat/completions ") {
                    return Ok::<(), std::io::Error>(());
                }
            }
        });
        let mut command = Command::new(env!("CARGO_BIN_EXE_hymt"));
        command.args([
            "--lang",
            "zh",
            "--force-translate-all",
            "--no-progress",
            "-y",
        ]);
        if buffered {
            command.arg("--no-stream");
        }
        let mut child = command
            .env("HOME", &home.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .await
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let finished = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::try_join!(
                stdout.read_to_end(&mut output),
                stderr.read_to_end(&mut errors),
                child.wait()
            )
        })
        .await;
        if !matches!(&finished, Ok(Ok(_))) {
            child.kill().await.unwrap();
            child.wait().await.unwrap();
        }
        provider.abort();
        let _ = provider.await;
        let (_, _, status) = finished.unwrap().unwrap();
        assert!(status.success(), "{}", String::from_utf8_lossy(&errors));
        assert_eq!(output, format!("{reply}\n").as_bytes());
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .ends_with(source));
        let history =
            hymt_cache::history::HistoryDB::new(home.0.join(".local/share/hymt/history.db"));
        assert_eq!(
            history.fetch_recent(None).unwrap()[0]
                .output_text
                .as_deref(),
            Some(format!("{reply}\n").as_str())
        );
    }
}

#[tokio::test]
async fn every_chunk_reaches_tee_before_its_terminal_event() {
    let home = TestHome::new();
    let source = "First source paragraph.\n\nSecond source paragraph.\n\nThird source paragraph.";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    std::fs::create_dir_all(home.0.join(".config/hymt")).unwrap();
    std::fs::write(home.0.join(".config/hymt/config.toml"), format!(
        "[endpoint]\nurl=\"http://{address}/v1\"\nbackend=\"openai_compatible\"\nmodel=\"test-model\"\n[translation]\ncontext_window=8192\nmax_output_tokens=1024\nconcurrency=2\ntimeout=20\nmax_retries=0\n[cache]\nenabled=false\n"
    )).unwrap();
    let releases: Arc<Vec<_>> = Arc::new((0..3).map(|_| tokio::sync::Notify::new()).collect());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let provider = tokio::spawn({
        let releases = Arc::clone(&releases);
        let requests = Arc::clone(&requests);
        async move {
            let mut handlers = tokio::task::JoinSet::new();
            loop {
                let (mut socket, _) = listener.accept().await?;
                let request = read_fixture_request(&mut socket, &Mutex::default()).await?;
                if request.starts_with(b"GET /v1/models ") {
                    let body = r#"{"data":[{"id":"test-model"}]}"#;
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
                    continue;
                }
                let raw = std::str::from_utf8(&request).unwrap();
                let payload: serde_json::Value =
                    serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                let prompt = payload["messages"][0]["content"].as_str().unwrap();
                let index = ["First", "Second", "Third"]
                    .iter()
                    .position(|name| prompt.contains(&format!("{name} source paragraph.")))
                    .unwrap();
                requests.lock().unwrap().push((index, payload));
                let releases = Arc::clone(&releases);
                handlers.spawn(async move {
                    let first = format!("data: {}\n\n", serde_json::json!({"choices":[{"index":0,"delta":{"content":format!("TOKEN_{index}")},"finish_reason":null}]}));
                    let last = format!("data: {}\n\ndata: [DONE]\n\n", serde_json::json!({"choices":[{"index":0,"delta":{"content":"_END"},"finish_reason":"stop"}]}));
                    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{first}", first.len()+last.len()).as_bytes()).await?;
                    socket.flush().await?;
                    releases[index].notified().await;
                    socket.write_all(last.as_bytes()).await?;
                    socket.shutdown().await
                });
                if requests.lock().unwrap().len() == 3 {
                    break;
                }
            }
            while let Some(result) = handlers.join_next().await {
                result.unwrap()?;
            }
            Ok::<_, std::io::Error>(())
        }
    });
    let stderr_path = home.0.join("stderr.txt");
    let mut child = Command::new(env!("CARGO_BIN_EXE_hymt"))
        .args(["-l", "zh", "--force-translate-all", "--no-progress", "-y"])
        .env("HOME", &home.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(&stderr_path).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pipe: Stdio = child.stdout.take().unwrap().try_into().unwrap();
    let output = home.0.join("tee.md");
    let mut tee = Command::new("/usr/bin/tee")
        .arg(&output)
        .stdin(pipe)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .await
        .unwrap();
    let mut stdout = tee.stdout.take().unwrap();
    let mut captured = Vec::new();
    let mut observations = Vec::new();
    for index in 0..3 {
        let expected = if index == 0 {
            "TOKEN_0".to_owned()
        } else {
            format!("_END\n\nTOKEN_{index}")
        };
        let mut bytes = vec![0; expected.len()];
        let observed =
            tokio::time::timeout(Duration::from_secs(5), stdout.read_exact(&mut bytes)).await;
        releases[index].notify_one();
        observations
            .push(observed.is_ok_and(|result| result.is_ok()) && bytes == expected.as_bytes());
        captured.extend(bytes);
        if !observations[index] {
            break;
        }
    }
    for release in releases.iter() {
        release.notify_one();
    }
    let finished = tokio::time::timeout(Duration::from_secs(20), async {
        stdout.read_to_end(&mut captured).await?;
        Ok::<_, std::io::Error>((child.wait().await?, tee.wait().await?))
    })
    .await;
    if !matches!(finished, Ok(Ok(_))) {
        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = tee.kill().await;
        let _ = tee.wait().await;
    }
    provider.abort();
    let _ = provider.await;
    assert_eq!(
        observations,
        [true, true, true],
        "each chunk must emit before terminal; stderr={}",
        std::fs::read_to_string(stderr_path).unwrap()
    );
    let (status, tee_status) = finished.unwrap().unwrap();
    assert!(status.success() && tee_status.success());
    assert_eq!(captured, b"TOKEN_0_END\n\nTOKEN_1_END\n\nTOKEN_2_END\n");
    assert_eq!(std::fs::read(output).unwrap(), captured);
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (index, payload) in requests.iter() {
        assert_eq!(payload["stream"], true, "chunk {index} must request SSE");
    }
}
