use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rusqlite::Connection;
use serde_json::{Value, json};

use super::{invoke, spec_fixture, structured};

mod benchmark;
mod cache;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod coding;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod coding_apply;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod coding_batch;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod coding_evaluation;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod coding_proposal;
mod history;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod impact;
mod patch;
mod recovery;
#[cfg(unix)]
mod repository;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod repository_index;
mod routing;
mod setup;
mod task_route;

const SHOW_OK: &str = r#"{"capabilities":["completion"]}"#;
const MODEL: &str = "test-model";

#[test]
fn plan_saves_schema_valid_snapshot_without_a_provider() {
    let project = initialized_project();
    let root = project.path();
    let data = structured(
        &invoke(
            root,
            &["plan", "Write a summary", "--output", "plan.json", "--json"],
        ),
        0,
    );
    let plan = &data["data"];
    validate_schema("task-plan", plan);
    let file: Value = serde_json::from_slice(&fs::read(root.join("plan.json")).unwrap()).unwrap();
    assert_eq!(&file, plan);
    let database = db(root);
    let stored: String = database
        .query_row(
            "SELECT plan_json FROM plans WHERE id = ?1",
            [plan["id"].as_str().unwrap()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), file);
    assert_eq!(count(&database, "runs"), 0);
    assert_eq!(count(&database, "projects"), 1);
    let journal_mode: String = database
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode, "wal");
}

#[test]
fn run_verifies_source_saves_exports_and_commits_the_journal() {
    let mock = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(
            json!({
                "summary": "The buffer starts blue.",
                "points": ["The document labels the buffer blue.", "<script>alert(1)</script>"],
                "evidence": [{"line": 2, "quote": "The buffer starts blue."}],
            }),
            Some((111, 42)),
        )),
    ]);
    let project = configured_project(mock.port, "");
    let root = project.path();
    fs::write(
        root.join("notes.txt"),
        "Status\nThe buffer starts blue.\nPrivate note from the test input.\n",
    )
    .unwrap();
    let output = invoke(
        root,
        &[
            "run",
            "Summarize the notes",
            "--input",
            "notes.txt",
            "--output",
            "export.md",
            "--budget-usd",
            "0",
            "--approval",
            "never",
            "--json",
        ],
    );
    let data = structured(&output, 0);
    let outcome = &data["data"];
    let result = &outcome["result"];
    validate_schema("task-result", result);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["verification"]["passed"], true);
    assert_eq!(result["usage"]["source"], "observed");
    assert_eq!(result["usage"]["input_tokens"], 111);
    assert_eq!(result["usage"]["output_tokens"], 42);
    assert!(result["usage"]["cost_usd"].is_null());

    let artifact = fs::read_to_string(outcome["artifact_path"].as_str().unwrap()).unwrap();
    assert!(artifact.contains("## Evidence"));
    assert!(artifact.contains("Line 2"));
    assert!(!artifact.contains("<script>"));
    assert_eq!(
        artifact,
        fs::read_to_string(root.join("export.md")).unwrap()
    );

    let database = db(root);
    let (status, artifact_path, stored_hash, limits): (String, String, String, String) = database
        .query_row(
            "SELECT runs.status, artifacts.path, artifacts.sha256, runs.limits_json
             FROM runs JOIN artifacts ON runs.id = artifacts.run_id",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(artifact_path, result["artifacts"][0].as_str().unwrap());
    assert_eq!(stored_hash, outcome["artifact_sha256"].as_str().unwrap());
    assert_eq!(
        serde_json::from_str::<Value>(&limits).unwrap()["max_api_cost_usd"],
        0.0
    );
    assert_eq!(
        task_states(&database),
        ["draft:completed", "report:completed"]
    );
    let events = records(
        &database,
        "SELECT event_type FROM journal_events ORDER BY seq",
    );
    assert_eq!(
        events,
        [
            "run.created",
            "plan.created",
            "task.ready",
            "step.intent",
            "model.started",
            "model.completed",
            "step.result",
            "task.verification_passed",
            "step.intent",
            "step.result",
            "step.intent",
            "step.result",
            "run.completed",
        ]
    );
    let plan_json: String = database
        .query_row("SELECT plan_json FROM plans", [], |row| row.get(0))
        .unwrap();
    assert!(!plan_json.contains("Private note from the test input."));

    let requests = mock.finish();
    assert_eq!(requests[0]["model"], MODEL);
    assert_eq!(requests[1]["stream"], true);
    assert!(requests[1].get("tools").is_none());
    // "Summarize the notes" is a summary, which runs at low effort.
    assert_eq!(requests[1]["options"]["num_predict"], 512);
    let user_prompt: Value =
        serde_json::from_str(requests[1]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        user_prompt["input_lines"][1],
        json!([2, "The buffer starts blue."])
    );
}

#[test]
fn run_without_input_produces_json_and_marks_missing_usage_unknown() {
    let mock = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), None)),
    ]);
    let project = configured_project(
        mock.port,
        "[reporting]\noutput_format = 'json'\ninclude_usage = false\n",
    );
    let output = invoke(project.path(), &["run", "Draft an answer", "--json"]);
    let data = structured(&output, 0);
    let outcome = &data["data"];
    assert_eq!(outcome["result"]["usage"]["source"], "unknown");
    assert!(outcome["result"]["usage"]["input_tokens"].is_null());
    let artifact: Value =
        serde_json::from_slice(&fs::read(outcome["artifact_path"].as_str().unwrap()).unwrap())
            .unwrap();
    assert!(artifact["usage"].is_null());
    assert_eq!(artifact["evidence"], json!([]));
    assert_eq!(artifact["summary"], valid_draft()["summary"]);
    mock.finish();
}

#[test]
fn routing_refuses_missing_providers_unsupported_reasoning_and_remote_endpoints() {
    let project = initialized_project();
    let args = ["run", "Write a report", "--json"];
    let no_provider = structured(&invoke(project.path(), &args), 3);
    assert_eq!(no_provider["error"]["code"], "provider_unavailable");

    configure(project.path(), "http://192.0.2.1", "");
    let remote = structured(&invoke(project.path(), &args), 4);
    assert_eq!(remote["error"]["code"], "policy_denied");

    configure(project.path(), "http://127.0.0.1:1", "");
    let reasoning = structured(
        &invoke(
            project.path(),
            &["--reasoning", "medium", "run", "Write a report", "--json"],
        ),
        2,
    );
    assert_eq!(reasoning["error"]["code"], "unsupported_reasoning");
    let strict = structured(
        &invoke(
            project.path(),
            &["--profile", "local-only", "run", "Write a report", "--json"],
        ),
        4,
    );
    assert_eq!(strict["error"]["code"], "policy_denied");
    assert!(!project.path().join(".iroute/state.db").exists());
}

#[test]
fn missing_or_remote_model_is_journaled_without_chat_or_artifacts() {
    for (show, exit, code) in [
        (
            Reply::status("/api/show", 404, r#"{"error":"test secret"}"#),
            3,
            "invalid_model",
        ),
        (
            Reply::show(r#"{"remote_host":"https://example.org","remote_model":"remote"}"#),
            4,
            "policy_denied",
        ),
    ] {
        let mock = serve(vec![show]);
        let project = configured_project(mock.port, "");
        let root = project.path();
        let output = invoke(root, &["run", "Write a report", "--json"]);
        assert_failed(root, &output, exit, code);
        assert_eq!(mock.finish().len(), 1);
        let events = records(
            &db(root),
            "SELECT event_type FROM journal_events ORDER BY seq",
        );
        assert!(!events.iter().any(|kind| kind == "model.started"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("test secret"));
    }
}

#[test]
fn token_preflight_and_observed_overrun_do_not_complete() {
    let project = configured_project(1, "[budget]\nmax_total_tokens = 32\n");
    let root = project.path();
    assert_failed(
        root,
        &invoke(root, &["run", "Create a report", "--json"]),
        6,
        "budget_exceeded",
    );
    let events = records(
        &db(root),
        "SELECT event_type FROM journal_events ORDER BY seq",
    );
    assert!(!events.iter().any(|kind| kind == "model.started"));

    let mock = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), Some((900, 4096)))),
    ]);
    let project = configured_project(mock.port, "");
    let root = project.path();
    assert_failed(
        root,
        &invoke(root, &["run", "Create a report", "--json"]),
        6,
        "budget_exceeded",
    );
    mock.finish();
}

#[test]
fn truncated_stream_and_fabricated_evidence_fail_verification() {
    let incomplete = json!({
        "model": MODEL, "message": { "role": "assistant", "content": "{}" }, "done": false,
    })
    .to_string();
    let fabricated = success_stream(
        json!({
            "summary": "Wrong source", "points": ["Content mismatch"],
            "evidence": [{"line": 1, "quote": "Not in the source"}],
        }),
        Some((15, 20)),
    );
    for stream in [incomplete, fabricated] {
        let mock = serve(vec![Reply::show(SHOW_OK), Reply::chat(stream)]);
        let project = configured_project(mock.port, "");
        let root = project.path();
        fs::write(root.join("notes.txt"), "This is the real source.").unwrap();
        let output = invoke(
            root,
            &["run", "Create a report", "--input", "notes.txt", "--json"],
        );
        assert_failed(root, &output, 5, "incomplete_report");
        mock.finish();
    }
}

#[test]
fn timeout_in_a_started_stream_leaves_a_failed_run() {
    let mut reply = Reply::chat(success_stream(valid_draft(), None));
    reply.delay = Duration::from_millis(1250);
    let mock = serve(vec![Reply::show(SHOW_OK), reply]);
    let project = configured_project(mock.port, "[budget]\nmax_wall_time_seconds = 1\n");
    let root = project.path();
    let output = invoke(root, &["run", "Create a report", "--json"]);
    assert_failed(root, &output, 3, "provider_timeout");
    mock.finish();
}

#[test]
fn output_overwrite_and_protected_inputs_are_refused_before_dispatch() {
    let project = configured_project(1, "");
    let root = project.path();
    fs::write(root.join("existing.md"), "Keep this").unwrap();
    fs::write(root.join(".env"), "secret").unwrap();

    let output = invoke(
        root,
        &[
            "run",
            "Create a report",
            "--output",
            "existing.md",
            "--json",
        ],
    );
    assert_eq!(structured(&output, 2)["error"]["code"], "output_exists");
    assert_eq!(
        fs::read_to_string(root.join("existing.md")).unwrap(),
        "Keep this"
    );
    let input = invoke(
        root,
        &["run", "Create a report", "--input", ".env", "--json"],
    );
    assert_eq!(structured(&input, 4)["error"]["code"], "policy_denied");
    assert!(!root.join(".iroute/state.db").exists());
}

fn initialized_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    structured(&invoke(project.path(), &["init", "--json"]), 0);
    project
}

fn configured_project(port: u16, extra: &str) -> tempfile::TempDir {
    let project = initialized_project();
    configure(project.path(), &format!("http://127.0.0.1:{port}"), extra);
    project
}

fn configure(root: &Path, endpoint: &str, extra: &str) {
    fs::write(
        root.join(".iroute/config.toml"),
        format!("schema_version = 1\n[providers.ollama]\ntype = 'ollama'\nendpoint = '{endpoint}'\n[slots.worker]\nmodel = 'ollama/{MODEL}'\n{extra}"),
    )
    .unwrap();
}

fn db(root: &Path) -> Connection {
    Connection::open(root.join(".iroute/state.db")).unwrap()
}

fn count(connection: &Connection, table: &str) -> u32 {
    connection
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn records(connection: &Connection, sql: &str) -> Vec<String> {
    connection
        .prepare(sql)
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

fn task_states(connection: &Connection) -> Vec<String> {
    records(
        connection,
        "SELECT id || ':' || status FROM tasks ORDER BY id",
    )
}

fn assert_failed(root: &Path, output: &std::process::Output, exit: i32, code: &str) {
    let envelope = structured(output, exit);
    let error = &envelope["error"];
    assert_eq!(error["code"], code, "{error}");
    let run_id = error["run_id"].as_str().unwrap();
    let connection = db(root);
    let status: (String, String) = connection
        .query_row(
            "SELECT status, error_code FROM runs WHERE id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, ("failed".to_owned(), code.to_owned()));
    assert_eq!(count(&connection, "artifacts"), 0);
    assert_eq!(task_states(&connection), ["draft:failed", "report:blocked"]);
    assert!(!root.join(".iroute/artifacts").exists());
}

fn validate_schema(name: &str, instance: &Value) {
    assert_eq!(instance["schema_version"], 1);
    let Some(contents) = spec_fixture("iroute-2.0-spec", &format!("schemas/{name}.schema.json"))
    else {
        return;
    };
    let schema = serde_json::from_str(&contents).unwrap();
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(instance)
        .unwrap();
}

fn valid_draft() -> Value {
    json!({ "summary": "A short answer.", "points": ["A concrete recommendation."], "evidence": [] })
}

fn success_stream(draft: Value, usage: Option<(u64, u64)>) -> String {
    let delta = json!({
        "model": MODEL, "message": {"role": "assistant", "content": draft.to_string()}, "done": false,
    });
    let mut final_frame =
        json!({"model": format!("{MODEL}:latest"), "done": true, "done_reason": "stop"});
    if let Some((input, output)) = usage {
        final_frame["prompt_eval_count"] = json!(input);
        final_frame["eval_count"] = json!(output);
    }
    format!("{delta}\n{final_frame}\n")
}

struct Reply {
    path: &'static str,
    code: u16,
    body: String,
    delay: Duration,
}

impl Reply {
    fn status(path: &'static str, code: u16, body: &str) -> Self {
        Self {
            path,
            code,
            body: body.to_owned(),
            delay: Duration::ZERO,
        }
    }

    fn show(body: &str) -> Self {
        Self::status("/api/show", 200, body)
    }

    fn chat(body: String) -> Self {
        Self {
            path: "/api/chat",
            code: 200,
            body,
            delay: Duration::ZERO,
        }
    }
}

struct Mock {
    port: u16,
    thread: JoinHandle<Vec<Value>>,
}

impl Mock {
    fn finish(self) -> Vec<Value> {
        self.thread.join().unwrap()
    }
}

fn serve(replies: Vec<Reply>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let thread = thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let mut stream = accept(&listener);
            requests.push(read_request(&mut stream, reply.path));
            write!(
                stream,
                "HTTP/1.1 {} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.code,
                reply.body.len(),
            )
            .unwrap();
            thread::sleep(reply.delay);
            let _ = stream.write_all(reply.body.as_bytes());
        }
        requests
    });
    Mock { port, thread }
}

fn accept(listener: &TcpListener) -> TcpStream {
    let start = Instant::now();
    loop {
        match listener.accept() {
            Ok((stream, _)) => return stream,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed() < Duration::from_secs(5) =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("Mock did not receive the expected request: {error}"),
        }
    }
}

fn read_request(stream: &mut TcpStream, path: &str) -> Value {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line.split_whitespace().nth(1), Some(path));
    let mut length = None;
    loop {
        line.clear();
        let count = reader.read_line(&mut line).unwrap();
        assert!(count > 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let Some(length) = length else {
        return Value::Null;
    };
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}
