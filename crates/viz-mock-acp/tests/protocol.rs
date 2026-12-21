//! Black-box protocol tests for `viz-mock-acp` over stdio.

#![expect(
    clippy::panic,
    clippy::too_many_lines,
    reason = "black-box protocol scenarios share a tiny stdio test client and assert wire messages"
)]

use std::{
    collections::HashSet,
    fs,
    io::{BufRead as _, BufReader, Write as _},
    path::Path,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Barrier,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(5);

struct Mock {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
}

impl Mock {
    fn start(dir: &Path, env: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_viz-mock-acp"));
        command
            .current_dir(dir)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("spawn viz-mock-acp");
        let stdin = child.stdin.take().expect("mock stdin");
        let stdout = child.stdout.take().expect("mock stdout");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                let Ok(value) = serde_json::from_str(line.trim()) else {
                    continue;
                };
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("mock stdin open");
        writeln!(stdin, "{message}").expect("write message");
        stdin.flush().expect("flush message");
    }

    fn recv(&self, context: &str) -> Value {
        self.rx
            .recv_timeout(TIMEOUT)
            .unwrap_or_else(|error| panic!("{context}: {error}"))
    }

    fn try_recv(&self, timeout: Duration) -> Option<Value> {
        match self.rx.recv_timeout(timeout) {
            Ok(value) => Some(value),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => panic!("mock stdout closed"),
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "call sites pass json! values directly"
    )]
    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let message = self.recv(&format!("response to {method} id {id}"));
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn wait_method(&self, method: &str) -> Value {
        loop {
            let message = self.recv(&format!("request {method}"));
            if message.get("method") == Some(&json!(method)) {
                return message;
            }
        }
    }

    fn open_session(&mut self, dir: &Path) -> String {
        let initialized = self.request(1, "initialize", json!({"protocolVersion": 1}));
        assert_eq!(
            initialized["result"]["protocolVersion"],
            json!(1),
            "initialize response: {initialized}"
        );
        let created = self.request(
            2,
            "session/new",
            json!({"cwd": dir.to_string_lossy(), "mcpServers": []}),
        );
        created["result"]["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    fn wait_success(mut self) -> ExitStatus {
        self.stdin.take();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                assert!(status.success(), "mock exited with {status}");
                return status;
            }
            if Instant::now() >= deadline {
                drop(self.child.kill());
                drop(self.child.wait());
                panic!("mock did not exit after stdin EOF");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + TIMEOUT;
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} was not created",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn concurrent_processes_append_whole_jsonl_records() {
    const WORKERS: usize = 8;
    const PROMPTS: usize = 40;

    let dir = TempDir::new().expect("temp dir");
    let log_path = dir.path().join("prompts.jsonl");
    let log_text = log_path.to_str().expect("log path").to_owned();
    let cwd = dir.path().to_path_buf();
    let mut expected = HashSet::new();
    for worker in 0..WORKERS {
        for index in 0..PROMPTS {
            expected.insert(format!("worker-{worker}-prompt-{index}"));
        }
    }
    let barrier = Arc::new(Barrier::new(WORKERS));
    let mut workers = Vec::new();
    for worker in 0..WORKERS {
        let barrier = Arc::clone(&barrier);
        let log_text = log_text.clone();
        let cwd = cwd.clone();
        workers.push(thread::spawn(move || {
            let mut mock = Mock::start(&cwd, &[("VIZ_MOCK_ACP_PROMPT_LOG", &log_text)]);
            let session = mock.open_session(&cwd);
            barrier.wait();
            for index in 0..PROMPTS {
                let text = format!("worker-{worker}-prompt-{index}");
                let response = mock.request(
                    10 + index as u64,
                    "session/prompt",
                    json!({
                        "sessionId": session,
                        "prompt": [{"type": "text", "text": text}],
                    }),
                );
                assert_eq!(
                    response["result"]["stopReason"],
                    json!("end_turn"),
                    "prompt response: {response}"
                );
            }
            let _status = mock.wait_success();
        }));
    }
    for worker in workers {
        worker.join().expect("worker thread");
    }

    let log = fs::read_to_string(&log_path).expect("read prompt log");
    let lines = log.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), WORKERS * PROMPTS, "exact prompt count");
    let mut seen = HashSet::new();
    for (index, line) in lines.iter().enumerate() {
        let record: Value = serde_json::from_str(line).unwrap_or_else(|error| {
            panic!(
                "log line {} is not valid JSON: {error}: {line:?}",
                index + 1
            )
        });
        let session = record["session"].as_str().expect("session string");
        assert!(session.starts_with("echo-"), "session id: {session}");
        let prompt = record["prompt"].as_str().expect("prompt string");
        assert!(expected.contains(prompt), "unexpected prompt: {prompt}");
        assert!(seen.insert(prompt.to_owned()), "duplicate prompt: {prompt}");
    }
    assert_eq!(seen, expected);
}

#[test]
fn form_answers_ignore_other_session_cancels_and_queue_requests() {
    let dir = TempDir::new().expect("temp dir");
    let mut mock = Mock::start(dir.path(), &[]);
    let session = mock.open_session(dir.path());

    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": "ask"}],
        },
    }));
    let elicitation = mock.wait_method("elicitation/create");
    mock.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": "echo-other"},
    }));
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 77,
        "method": "session/new",
        "params": {"cwd": dir.path().to_string_lossy(), "mcpServers": []},
    }));
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": elicitation["id"],
        "result": {"action": "accept", "content": {"color": "red"}},
    }));

    let deadline = Instant::now() + TIMEOUT;
    let mut prompt_response = None;
    let mut queued_response = None;
    let mut echo = None;
    while prompt_response.is_none() || queued_response.is_none() {
        assert!(Instant::now() < deadline, "responses before timeout");
        let message = mock.recv("form and queued responses");
        if message["method"] == json!("session/update") {
            if let Some(text) = message["params"]["update"]["content"]["text"].as_str()
                && text == "echo: color red"
            {
                echo = Some(text.to_owned());
            }
        } else if message["id"] == json!(10) {
            prompt_response = Some(message);
        } else if message["id"] == json!(77) {
            queued_response = Some(message);
        }
    }
    let prompt_response = prompt_response.expect("prompt response");
    assert_eq!(
        prompt_response["result"]["stopReason"],
        json!("end_turn"),
        "wrong-session cancel must not cancel the active turn: {prompt_response}"
    );
    assert_eq!(echo.as_deref(), Some("echo: color red"));
    let queued_response = queued_response.expect("queued response");
    assert!(
        queued_response["result"]["sessionId"]
            .as_str()
            .is_some_and(|id| id.starts_with("echo-")),
        "queued request response: {queued_response}"
    );
    mock.wait_success();
}

#[test]
fn cancelled_form_answers_end_the_turn_as_cancelled_without_echo() {
    let dir = TempDir::new().expect("temp dir");
    let mut mock = Mock::start(dir.path(), &[]);
    let session = mock.open_session(dir.path());

    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": "ask"}],
        },
    }));
    let elicitation = mock.wait_method("elicitation/create");
    mock.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session},
    }));
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": elicitation["id"],
        "result": {"action": "accept", "content": {"color": "red"}},
    }));

    let deadline = Instant::now() + TIMEOUT;
    let response = loop {
        assert!(
            Instant::now() < deadline,
            "cancelled response before timeout"
        );
        let message = mock.recv("cancelled form response");
        if message["method"] == json!("session/update")
            && let Some(text) = message["params"]["update"]["content"]["text"].as_str()
        {
            assert!(
                !text.starts_with("echo:"),
                "cancelled form must not echo a decline: {text}"
            );
        }
        if message["id"] == json!(10) {
            break message;
        }
    };
    assert_eq!(
        response["result"]["stopReason"],
        json!("cancelled"),
        "cancelled form response: {response}"
    );
    mock.wait_success();
}

#[test]
fn wait_cancel_ignores_other_sessions_and_cancels_the_active_session() {
    let dir = TempDir::new().expect("temp dir");
    let mut mock = Mock::start(dir.path(), &[]);
    let session = mock.open_session(dir.path());

    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": "wait-cancel"}],
        },
    }));
    loop {
        let message = mock.recv("waiting update");
        if message["method"] == json!("session/update")
            && message["params"]["update"]["content"]["text"] == json!("waiting")
        {
            break;
        }
    }
    mock.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": "echo-other"},
    }));
    assert!(
        mock.try_recv(Duration::from_millis(100)).is_none(),
        "wrong-session cancel must not end wait-cancel"
    );
    mock.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session},
    }));
    let response = loop {
        let message = mock.recv("wait-cancel response");
        if message["id"] == json!(10) {
            break message;
        }
    };
    assert_eq!(
        response["result"]["stopReason"],
        json!("cancelled"),
        "wait-cancel response: {response}"
    );
    mock.wait_success();
}

#[test]
fn expire_question_exits_cleanly_on_stdin_eof_before_gate() {
    let dir = TempDir::new().expect("temp dir");
    let gate = dir.path().join("never-created");
    let mut mock = Mock::start(dir.path(), &[]);
    let session = mock.open_session(dir.path());
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": format!("expire-question {}", gate.display())}],
        },
    }));
    let _question = mock.wait_method("elicitation/create");
    let status = mock.wait_success();
    assert!(status.success());
}

#[test]
fn expire_question_cancels_promptly_and_later_prompts_succeed() {
    let dir = TempDir::new().expect("temp dir");
    let first_gate = dir.path().join("never-created");
    let second_gate = dir.path().join("second-gate");
    let mut mock = Mock::start(dir.path(), &[]);
    let session = mock.open_session(dir.path());

    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": format!("expire-question {}", first_gate.display())}],
        },
    }));
    let first_question = mock.wait_method("elicitation/create");
    mock.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session},
    }));
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": first_question["id"],
        "result": {"action": "cancel"},
    }));
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": format!("expire-question {}", second_gate.display())}],
        },
    }));

    let first_response = loop {
        let message = mock.recv("first cancelled prompt response");
        if message["id"] == json!(10) {
            break message;
        }
    };
    assert_eq!(
        first_response["result"]["stopReason"],
        json!("cancelled"),
        "expire-question cancelled before its gate: {first_response}"
    );
    let second_question = mock.wait_method("elicitation/create");
    assert_ne!(
        first_question["id"], second_question["id"],
        "each form request uses a unique request id"
    );
    fs::write(&second_gate, "open").expect("open second gate");
    let cancel_request = mock.wait_method("$/cancel_request");
    assert_eq!(
        cancel_request["params"]["requestId"], second_question["id"],
        "withdraw request targets the second form"
    );
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": second_question["id"],
        "result": {"action": "cancel"},
    }));

    let deadline = Instant::now() + TIMEOUT;
    let mut second_response = None;
    let mut echoes = Vec::new();
    while second_response.is_none() {
        assert!(
            Instant::now() < deadline,
            "second prompt response before timeout"
        );
        let message = mock.recv("expire cancellation responses");
        if message["method"] == json!("session/update") {
            if let Some(text) = message["params"]["update"]["content"]["text"].as_str()
                && text.starts_with("echo:")
            {
                echoes.push(text.to_owned());
            }
        } else if message["id"] == json!(11) {
            second_response = Some(message);
        }
    }
    let second_response = second_response.expect("second response");
    assert_eq!(
        second_response["result"]["stopReason"],
        json!("end_turn"),
        "later prompt succeeds after a cancelled form response: {second_response}"
    );
    assert_eq!(echoes, ["echo: expired outcome=cancel"]);
    mock.wait_success();
}

#[test]
fn hold_ignores_cancel_but_exits_on_stdin_eof() {
    let dir = TempDir::new().expect("temp dir");
    let gate = dir.path().join("release");
    let mut mock = Mock::start(dir.path(), &[]);
    let session = mock.open_session(dir.path());
    mock.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": session,
            "prompt": [{"type": "text", "text": format!("hold {}", gate.display())}],
        },
    }));
    wait_for_file(&dir.path().join("release.started"));
    mock.send(&json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": {"sessionId": session},
    }));
    thread::sleep(Duration::from_millis(100));
    assert!(
        mock.child.try_wait().expect("try_wait").is_none(),
        "hold must ignore cancellation until its gate opens"
    );
    let status = mock.wait_success();
    assert!(status.success());
}
