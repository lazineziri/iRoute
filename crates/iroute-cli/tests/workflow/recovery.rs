use std::{
    env, fs,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use iroute_app::{
    ConfigOverrides, EffectiveConfig, ProjectPaths,
    execution::{self, RunRequest},
};
use iroute_core::PolicyCeiling;
use serde_json::json;

use super::{
    Reply, SHOW_OK, configured_project, count, db, invoke, records, serve, structured,
    success_stream,
};

const PAUSE_ENV: &str = "IROUTE_TEST_CRASH_AT";
const GOAL_ENV: &str = "IROUTE_TEST_RECOVERY_GOAL";
const REVIEW_ENV: &str = "IROUTE_TEST_RECOVERY_REVIEW";
const BATCH_REVIEW_ENV: &str = "IROUTE_TEST_RECOVERY_BATCH_REVIEW";
const BATCH_RESUME_ENV: &str = "IROUTE_TEST_RECOVERY_BATCH_RESUME";
const GOAL: &str = "Summarize the buffer notes";
const BLUE: &str = "The buffer starts blue.";
const GREEN: &str = "The buffer starts green.";

#[test]
fn interrupted_process_worker() {
    let Ok(pause) = env::var(PAUSE_ENV) else {
        return;
    };
    let root = env::current_dir().unwrap();
    let goal = env::var(GOAL_ENV).unwrap();
    let paths = ProjectPaths::discover(Some(&root), &root).unwrap();
    let effective = EffectiveConfig::load(
        &paths,
        ConfigOverrides::default(),
        &PolicyCeiling::default(),
    )
    .unwrap();
    let progress = |message: &str| {
        if message == pause {
            fs::write(root.join("test-paused"), b"ready").unwrap();
            loop {
                thread::park();
            }
        }
    };
    let result = if let Ok(id) = env::var(BATCH_RESUME_ENV) {
        execution::resume(&paths, &effective.config, &id, false, progress)
    } else if env::var_os(BATCH_REVIEW_ENV).is_some() {
        execution::review_repository(
            &paths,
            &effective.config,
            execution::RepositoryReviewRequest {
                path: Some(Path::new("src")),
                focus: iroute_core::report::ReviewFocus::Quality,
                batched: true,
                output: Some(Path::new("review.json")),
                allow_remote: false,
            },
            progress,
        )
    } else {
        execution::run(
            &paths,
            &effective.config,
            RunRequest {
                goal: &goal,
                input: Some(Path::new("notes.txt")),
                output: Some(Path::new("report.md")),
                budget_usd: Some(0.0),
                route: Default::default(),
                source_summary: false,
                verify_with: env::var_os(REVIEW_ENV).map(|_| iroute_core::Position::Architect),
                reuse: false,
                chatgpt_preview: None,
                auto_route: false,
            },
            progress,
        )
    };
    panic!("Worker did not reach {pause}: {:?}", result.err());
}

#[cfg(unix)]
#[test]
fn large_review_resumes_473_source_ranges_and_publishes_26_verified_parts() {
    const FILES: usize = 472;
    const BATCHES: usize = 26;
    let mut exchange = Vec::new();
    for batch in 1..=BATCHES {
        exchange.extend(batch_replies(if batch == BATCHES { 58 } else { 1 }));
    }
    let mock = serve(exchange);
    let project = configured_project(
        mock.port,
        "[reporting]\noutput_format = 'json'\n[context]\nmax_input_files = 480\n",
    );
    let root = project.path();
    batch_repo(root, FILES);

    let preview = structured(
        &invoke(root, &["review", "src", "--batched", "--preview", "--json"]),
        0,
    );
    assert_eq!(preview["data"]["source_ranges"], 473);
    assert_eq!(preview["data"]["batches"], BATCHES);
    assert_eq!(preview["data"]["selected_files"], FILES);
    assert_eq!(preview["data"]["omitted_files"], 1);
    assert!(!root.join(".iroute/state.db").exists());

    let worker = pause_batched_review(root, "Verified review batch 13 of 26", None);
    let run = run_id(root);
    worker.kill();
    let connection = db(root);
    let verified_parts = || {
        records(
            &connection,
            "SELECT json_extract(payload_json, '$.step_id') FROM journal_events WHERE event_type = 'review.part_verified' ORDER BY seq",
        )
    };
    assert_eq!(verified_parts().len(), 13);
    assert_eq!(count(&connection, "step_intents"), 13);
    assert_eq!(count(&connection, "artifacts"), 0);
    assert!(!root.join("review.json").exists());
    let history = structured(&invoke(root, &["status", "--json"]), 0);
    assert_eq!(
        history["data"]["history"]["interrupted_runs"][0]["run_id"],
        run
    );

    let source = root.join("src/file-000.txt");
    let original = fs::read(&source).unwrap();
    fs::write(&source, "A changed first source.").unwrap();
    let stale = structured(&invoke(root, &["resume", "--json"]), 4);
    assert_eq!(stale["error"]["code"], "stale_source");
    assert_eq!(verified_parts().len(), 13);
    fs::write(&source, original).unwrap();

    pause_batched_review(
        root,
        "Verified all review batches and saved the final report checkpoint",
        Some(&run),
    )
    .kill();
    assert_eq!(verified_parts().len(), BATCHES);
    assert_eq!(count(&connection, "artifacts"), 0);
    assert_eq!(count(&connection, "report_checkpoints"), 1);
    assert!(!root.join("review.json").exists());
    let requests = mock.finish();

    let outcome = structured(&invoke(&root.join("src"), &["resume", "--json"]), 0);
    let result = &outcome["data"]["result"];
    super::validate_schema("task-result", result);
    assert_eq!(result["run_id"], run);
    assert_eq!(result["verification"]["passed"], true);
    assert_eq!(result["attempts"], BATCHES);
    assert_eq!(result["usage"]["input_tokens"], 30 * BATCHES);
    assert_eq!(result["usage"]["output_tokens"], 20 * BATCHES);
    assert_eq!(
        verified_parts(),
        (1..=BATCHES)
            .map(|index| format!("review-part-{index}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(count(&connection, "artifacts"), 1);
    assert_eq!(count(&connection, "report_checkpoints"), 0);

    let latest = structured(&invoke(root, &["reports", "show", "--json"]), 0);
    assert_eq!(
        latest["data"]["artifact_sha256"],
        outcome["data"]["artifact_sha256"]
    );
    let content = latest["data"]["content"].as_str().unwrap();
    assert_eq!(
        fs::read_to_string(root.join("review.json")).unwrap(),
        content
    );
    let report: serde_json::Value = serde_json::from_str(content).unwrap();
    assert_eq!(report["repository"]["source_ranges"], 473);
    assert_eq!(report["repository"]["batches"], BATCHES);
    let parts = report["parts"].as_array().unwrap();
    assert_eq!(parts.len(), BATCHES);
    assert_eq!(
        parts
            .iter()
            .map(|part| part["ranges"].as_array().unwrap().len())
            .sum::<usize>(),
        473
    );
    let finding = &parts[BATCHES - 1]["findings"][0]["evidence"];
    assert_eq!(finding["path"], "src/file-471.txt");
    assert_eq!(finding["line"], 49);
    assert_eq!(finding["quote"], "Evidence after the range boundary.");
    assert_eq!(resume_ok(root, &run), outcome);

    assert_eq!(requests.len(), BATCHES * 2);
    let (exchanges, trailing) = requests.as_chunks::<2>();
    assert!(trailing.is_empty());
    let ranges: Vec<_> = exchanges
        .iter()
        .flat_map(|pair| {
            let prompt = pair[1]["messages"][1]["content"].as_str().unwrap();
            assert!(!prompt.contains("fixture-credential"));
            let prompt: serde_json::Value = serde_json::from_str(prompt).unwrap();
            prompt["input_files"].as_array().unwrap().clone()
        })
        .collect();
    assert_eq!(ranges.len(), 473);
    let paths: std::collections::BTreeSet<_> = ranges
        .iter()
        .map(|range| range["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths.len(), FILES);
}

#[cfg(unix)]
#[test]
fn an_uncertain_review_batch_is_never_repeated_or_published() {
    let mut exchange = batch_replies(1);
    exchange.push(Reply::show(SHOW_OK));
    let mock = serve(exchange);
    let project = configured_project(mock.port, "");
    let root = project.path();
    batch_repo(root, 20);
    pause_batched_review(root, "Reviewing batch 2", None).kill();
    assert_eq!(mock.finish().len(), 3);
    assert_eq!(step_state(root, "review-part-1"), "applied");
    assert_eq!(step_state(root, "review-part-2"), "pending");

    let outcome = structured(&invoke(root, &["resume", "--json"]), 7);
    assert_eq!(outcome["error"]["code"], "inference_uncertain");
    assert_eq!(step_state(root, "review-part-2"), "uncertain");
    assert_eq!(count(&db(root), "artifacts"), 0);
    assert!(!root.join("review.json").exists());
}

#[cfg(unix)]
fn batch_repo(root: &Path, files: usize) {
    use super::repository::git;
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    for index in 0..files {
        let text = match index {
            0..=6 => format!("Source {index:03} {}\n", "a".repeat(1900)),
            471 => format!(
                "The start of this file.\n{}Evidence after the range boundary.\n",
                "\n".repeat(47)
            ),
            _ => format!("Source {index:03} describes the fixture.\n"),
        };
        fs::write(root.join(format!("src/file-{index:03}.txt")), text).unwrap();
    }
    fs::write(root.join("src/protected.txt"), "sk-proj-fixture-credential").unwrap();
    git(root, &["add", "--", "src"]);
}

#[cfg(unix)]
fn batch_replies(line: usize) -> Vec<Reply> {
    vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(
            json!({
                "summary": "Review of this batch.",
                "findings": [{"point": "The cited source documents this fixture.", "line": line}],
            }),
            Some((30, 20)),
        )),
    ]
}

#[cfg(unix)]
fn pause_batched_review(root: &Path, phase: &str, resume: Option<&str>) -> PausedChild {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .env(PAUSE_ENV, phase)
        .env(GOAL_ENV, "Batched review")
        .env(BATCH_REVIEW_ENV, "1");
    if let Some(id) = resume {
        command.env(BATCH_RESUME_ENV, id);
    }
    pause_worker_with_timeout(
        root,
        phase,
        command,
        "workflow::recovery::interrupted_process_worker",
        Duration::from_secs(15),
    )
}

#[test]
fn killed_before_model_intent_resumes_once_and_rejects_a_concurrent_owner() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    let worker = pause_run(root, "Checking configured model");
    let run = run_id(root);
    let active = structured(&invoke(root, &["resume", &run, "--json"]), 7);
    assert_eq!(active["error"]["code"], "run_active");
    let contextual_active = structured(&invoke(root, &["resume", "--json"]), 7);
    assert_eq!(contextual_active["error"]["code"], "run_active");
    worker.kill();
    assert_eq!(count(&db(root), "step_intents"), 0);
    let nested = root.join("src").join("nested");
    fs::create_dir_all(&nested).unwrap();
    let resumed = structured(&invoke(&nested, &["resume", "--json"]), 0);
    assert_eq!(resumed["data"]["result"]["run_id"], run);
    assert_eq!(resumed["data"]["result"]["usage"]["input_tokens"], 20);
    assert_eq!(mock.finish().len(), 2);
    assert_eq!(step_state(root, "model"), "applied");
    assert_eq!(resume_ok(root, &run), resumed);
    let finished = structured(&invoke(&nested, &["resume", "--json"]), 7);
    assert_eq!(finished["error"]["code"], "no_interrupted_runs");
}

#[test]
fn ambiguous_project_resume_lists_only_interrupted_runs_without_starting_one() {
    let project = configured_project(1, "");
    let root = project.path();
    pause_run_with_goal(root, "Checking configured model", "Summarize notes").kill();
    pause_run_with_goal(root, "Checking configured model", "Draft release notes").kill();
    let active = pause_run_with_goal(root, "Checking configured model", "Still in progress");
    let result = structured(&invoke(root, &["resume", "--json"]), 7);
    assert_eq!(result["error"]["code"], "resume_selection_required");
    let candidates = result["error"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["goal"], "Draft release notes");
    assert_eq!(candidates[1]["goal"], "Summarize notes");
    assert!(candidates[0]["started_at"].as_str().unwrap().ends_with('Z'));

    let plain = invoke(root, &["resume", "--non-interactive"]);
    assert_eq!(plain.status.code(), Some(7));
    let diagnostic = String::from_utf8(plain.stderr).unwrap();
    assert!(diagnostic.contains(candidates[0]["run_id"].as_str().unwrap()));
    assert!(diagnostic.contains("Summarize notes"));
    assert_eq!(count(&db(root), "step_intents"), 0);
    active.kill();
}

#[test]
fn project_history_preserves_old_checkpoint_and_reports_its_live_owner() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    let worker = pause_run(root, "Verified report checkpoint recorded");
    let run = run_id(root);
    {
        let connection = db(root);
        connection.execute(
            "UPDATE runs SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-61 days') WHERE id = ?1",
            [&run],
        ).unwrap();
        assert_eq!(count(&connection, "report_checkpoints"), 1);
    }
    let status = || structured(&invoke(root, &["status", "--json"]), 0)["data"]["history"].clone();
    let active = status();
    assert_eq!(active["active_runs"][0]["run_id"], run);
    assert!(active["interrupted_runs"].as_array().unwrap().is_empty());
    assert_eq!(active["older_runs"]["completed"], 0);
    assert!(active["latest_report"].is_null());
    worker.kill();
    mock.finish();

    let interrupted = status();
    assert!(interrupted["active_runs"].as_array().unwrap().is_empty());
    assert_eq!(interrupted["interrupted_runs"][0]["run_id"], run);
    assert_eq!(count(&db(root), "report_checkpoints"), 1);
    let resumed = structured(&invoke(root, &["resume", "--json"]), 0);
    assert_eq!(resumed["data"]["result"]["run_id"], run);
    assert_eq!(status()["latest_report"]["run_id"], run);
}

#[test]
fn project_resume_without_history_does_not_create_state() {
    let project = super::initialized_project();
    let root = project.path();
    let result = structured(&invoke(root, &["resume", "--json"]), 7);
    assert_eq!(result["error"]["code"], "no_interrupted_runs");
    assert!(!root.join(".iroute/state.db").exists());
}

#[test]
fn changed_route_and_expired_original_budget_prevent_dispatch_after_restart() {
    let project = configured_project(1, "[budget]\nmax_wall_time_seconds = 1\n");
    let root = project.path();
    pause_run(root, "Checking configured model").kill();
    let run = run_id(root);
    let changed = structured(
        &invoke(root, &["--profile", "economy", "resume", &run, "--json"]),
        7,
    );
    assert_eq!(changed["error"]["code"], "stale_config");

    thread::sleep(Duration::from_millis(1100));
    super::configure(
        root,
        "http://127.0.0.1:1",
        "[budget]\nmax_wall_time_seconds = 60\n",
    );
    let expired = structured(&invoke(root, &["resume", &run, "--json"]), 6);
    assert_eq!(expired["error"]["code"], "budget_exceeded");
    assert_eq!(count(&db(root), "step_intents"), 0);
}

#[test]
fn an_uncertain_inference_is_never_sent_again() {
    for (phase, expected_calls) in [
        ("Generating structured report", 1),
        ("Verifying report draft", 2),
    ] {
        let mut exchange = replies(BLUE);
        exchange.truncate(expected_calls);
        let mock = serve(exchange);
        let project = configured_project(mock.port, "");
        let root = project.path();
        pause_run(root, phase).kill();
        assert_eq!(mock.finish().len(), expected_calls);
        let run = run_id(root);
        assert_eq!(step_state(root, "model"), "pending");
        let database = db(root);
        assert_eq!(count(&database, "report_checkpoints"), 0);
        for _ in 0..2 {
            let outcome = structured(&invoke(root, &["resume", &run, "--json"]), 7);
            assert_eq!(outcome["error"]["code"], "inference_uncertain");
        }
        assert_eq!(step_state(root, "model"), "uncertain");
        let events = records(
            &database,
            "SELECT event_type FROM journal_events ORDER BY seq",
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| *event == "model.started")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| *event == "step.uncertain")
                .count(),
            1
        );
        assert!(!root.join("report.md").exists());
    }
}

#[test]
fn recovery_reuses_the_draft_and_refuses_an_uncertain_review() {
    for uncertain in [false, true] {
        let mut exchange = replies(BLUE);
        exchange.push(Reply::show(SHOW_OK));
        if !uncertain {
            exchange.push(Reply::chat(success_stream(
                json!({"accepted": true}),
                Some((32, 2)),
            )));
        }
        let mock = serve(exchange);
        let project = configured_project(
            mock.port,
            "[slots.architect]\nmodel = 'ollama/test-model'\n",
        );
        let root = project.path();
        pause_run_worker(
            root,
            if uncertain {
                "Reviewing verified draft"
            } else {
                "Verified report checkpoint recorded"
            },
            GOAL,
            true,
        )
        .kill();
        let id = run_id(root);
        assert_eq!(step_state(root, "model"), "applied");
        assert_eq!(count(&db(root), "report_checkpoints"), 1);
        if uncertain {
            let error = structured(&invoke(root, &["resume", "--json"]), 7);
            assert_eq!(error["error"]["code"], "inference_uncertain");
            assert_eq!(step_state(root, "review-model"), "uncertain");
            assert!(!root.join("report.md").exists());
            assert_eq!(mock.finish().len(), 3);
        } else {
            let result = resume_ok(root, &id);
            assert_eq!(result["data"]["review"]["executor"]["slot"], "architect");
            assert_eq!(mock.finish().len(), 4);
        }
    }
}

#[test]
fn published_export_is_reconciled_without_rewriting_or_inference() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    pause_run(root, "Report export published").kill();
    assert_eq!(mock.finish().len(), 2);
    let run = run_id(root);
    let output = root.join("report.md");
    let bytes = fs::read(&output).unwrap();
    let modified = fs::metadata(&output).unwrap().modified().unwrap();
    assert_eq!(step_state(root, "artifact"), "applied");
    assert_eq!(step_state(root, "export"), "pending");
    assert_eq!(count(&db(root), "report_checkpoints"), 1);
    assert_eq!(count(&db(root), "artifacts"), 0);

    let outcome = resume_ok(root, &run);
    assert_eq!(fs::read(&output).unwrap(), bytes);
    assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), modified);
    assert_eq!(step_state(root, "export"), "applied");
    assert_eq!(count(&db(root), "report_checkpoints"), 0);
    assert_eq!(count(&db(root), "artifacts"), 1);
    let event_count = count(&db(root), "journal_events");
    assert_eq!(resume_ok(root, &run), outcome);
    assert_eq!(count(&db(root), "journal_events"), event_count);
}

#[test]
fn missing_or_changed_export_is_never_recreated_or_overwritten() {
    for replace in [false, true] {
        let mock = serve(replies(BLUE));
        let project = configured_project(mock.port, "");
        let root = project.path();
        pause_run(root, "Report export published").kill();
        mock.finish();
        let output = root.join("report.md");
        let expected = if replace {
            fs::write(&output, "Keep this newer file.").unwrap();
            "effect_conflict"
        } else {
            fs::remove_file(&output).unwrap();
            "effect_uncertain"
        };
        let outcome = structured(&invoke(root, &["resume", &run_id(root), "--json"]), 7);
        assert_eq!(outcome["error"]["code"], expected);
        if replace {
            assert_eq!(
                fs::read_to_string(&output).unwrap(),
                "Keep this newer file."
            );
        } else {
            assert!(!output.exists());
        }
        assert_eq!(count(&db(root), "artifacts"), 0);
    }
}

#[test]
fn interrupted_private_publication_can_resume_but_current_export_policy_still_applies() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    pause_run(root, "Artifact intent recorded").kill();
    mock.finish();
    assert_eq!(step_state(root, "artifact"), "pending");
    assert!(!root.join(".iroute/artifacts").exists());

    let local = root.join(".iroute/config.local.toml");
    fs::write(
        &local,
        "schema_version = 1\n[security]\nsandbox = 'read-only'\n",
    )
    .unwrap();
    let run = run_id(root);
    let outcome = structured(&invoke(root, &["resume", &run, "--json"]), 4);
    assert_eq!(outcome["error"]["code"], "policy_denied");
    assert!(!root.join(".iroute/artifacts").exists());
    fs::remove_file(local).unwrap();

    resume_ok(root, &run);
    assert_eq!(step_state(root, "artifact"), "applied");
    assert!(root.join("report.md").is_file());
}

#[test]
fn killed_after_commit_resumes_read_only_and_detects_artifact_tampering() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    pause_run(root, "Report committed").kill();
    mock.finish();
    let database = db(root);
    assert_eq!(records(&database, "SELECT status FROM runs"), ["completed"]);
    let journal_size = count(&database, "journal_events");
    let run = run_id(root);
    fs::write(
        root.join(".iroute/config.local.toml"),
        "schema_version = 1\n[security]\nsandbox = 'read-only'\n",
    )
    .unwrap();
    let result = resume_ok(root, &run);
    let path = result["data"]["artifact_path"].as_str().unwrap();
    assert!(Path::new(path).is_file());
    assert_eq!(count(&database, "journal_events"), journal_size);

    fs::write(path, "unexpected replacement").unwrap();
    let rejected = structured(&invoke(root, &["resume", &run, "--json"]), 7);
    assert_eq!(rejected["error"]["code"], "effect_conflict");
    assert_eq!(fs::read_to_string(path).unwrap(), "unexpected replacement");
    assert_eq!(count(&database, "journal_events"), journal_size);
}

#[test]
fn source_drift_requires_a_fresh_run_with_a_new_snapshot() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    pause_run(root, "Verified report checkpoint recorded").kill();
    mock.finish();
    let old_run = run_id(root);
    fs::write(root.join("notes.txt"), GREEN).unwrap();

    let stale = structured(&invoke(root, &["resume", &old_run, "--json"]), 4);
    assert_eq!(stale["error"]["code"], "stale_source");
    assert!(!root.join("report.md").exists());

    let fresh_mock = serve(replies(GREEN));
    super::configure(root, &format!("http://127.0.0.1:{}", fresh_mock.port), "");
    let new_run = structured(
        &invoke(
            root,
            &[
                "run",
                "Summarize the buffer notes",
                "--input",
                "notes.txt",
                "--output",
                "report.md",
                "--json",
            ],
        ),
        0,
    );
    let requests = fresh_mock.finish();
    assert!(
        requests[1]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains(GREEN)
    );
    assert_ne!(new_run["data"]["result"]["run_id"], old_run);
    assert!(
        fs::read_to_string(root.join("report.md"))
            .unwrap()
            .contains("starts green")
    );
    let digests = records(&db(root), "SELECT DISTINCT source_digest FROM plans");
    assert_eq!(digests.len(), 2);
}

#[test]
fn migration_preserves_completed_reports_from_schema_one() {
    let mock = serve(replies(BLUE));
    let project = configured_project(mock.port, "");
    let root = project.path();
    pause_run(root, "Report committed").kill();
    mock.finish();
    let run = run_id(root);
    let database = db(root);
    database
        .execute_batch(
            "DROP TABLE cache_entries;
         DROP TABLE step_intents;
         DROP TABLE run_recovery;
         DROP TABLE report_checkpoints;
         PRAGMA user_version = 1;",
        )
        .unwrap();
    let history = structured(&invoke(root, &["reports", "show", "--json"]), 0);
    assert_eq!(history["data"]["run_id"], run);
    assert_eq!(
        database
            .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
            .unwrap(),
        1
    );
    let result = resume_ok(root, &run);
    assert!(result["data"].get("export_path").is_none());
    assert_eq!(result["data"]["result"]["run_id"], run);
    let version: u32 = database
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 3);
    assert_eq!(count(&database, "artifacts"), 1);
}

fn replies(quote: &str) -> Vec<Reply> {
    vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(
            json!({
                "summary": quote,
                "points": [quote],
                "evidence": [{"line": 1, "quote": quote}],
            }),
            Some((20, 10)),
        )),
    ]
}

fn run_id(root: &Path) -> String {
    db(root)
        .query_row("SELECT id FROM runs", [], |row| row.get(0))
        .unwrap()
}

fn step_state(root: &Path, step: &str) -> String {
    db(root)
        .query_row(
            "SELECT state FROM step_intents WHERE step_id = ?1",
            [step],
            |row| row.get(0),
        )
        .unwrap()
}

fn resume_ok(root: &Path, id: &str) -> serde_json::Value {
    let response = structured(&invoke(root, &["resume", id, "--json"]), 0);
    assert_eq!(response["data"]["result"]["status"], "completed");
    assert_eq!(response["data"]["result"]["run_id"], id);
    response
}

pub(super) struct PausedChild(Child);

impl PausedChild {
    pub(super) fn kill(mut self) {
        self.0.kill().unwrap();
        assert!(!self.0.wait().unwrap().success());
    }
}

impl Drop for PausedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn pause_run(root: &Path, phase: &str) -> PausedChild {
    pause_run_with_goal(root, phase, GOAL)
}

fn pause_run_with_goal(root: &Path, phase: &str, goal: &str) -> PausedChild {
    pause_run_worker(root, phase, goal, false)
}

fn pause_run_worker(root: &Path, phase: &str, goal: &str, review: bool) -> PausedChild {
    fs::write(root.join("notes.txt"), BLUE).unwrap();
    let mut command = Command::new(env::current_exe().unwrap());
    command.env_remove(REVIEW_ENV);
    if review {
        command.env(REVIEW_ENV, "architect");
    }
    command.env(PAUSE_ENV, phase).env(GOAL_ENV, goal);
    pause_worker(
        root,
        phase,
        command,
        "workflow::recovery::interrupted_process_worker",
    )
}

pub(super) fn pause_worker(root: &Path, phase: &str, command: Command, test: &str) -> PausedChild {
    pause_worker_with_timeout(root, phase, command, test, Duration::from_secs(5))
}

pub(super) fn pause_worker_with_timeout(
    root: &Path,
    phase: &str,
    mut command: Command,
    test: &str,
    timeout: Duration,
) -> PausedChild {
    let ready = root.join("test-paused");
    if ready.exists() {
        fs::remove_file(&ready).unwrap();
    }
    let mut worker = PausedChild(
        command
            .current_dir(root)
            .env("HOME", root.join("test-home"))
            .env("XDG_CONFIG_HOME", root.join("test-user-config"))
            .args(["--exact", test, "--nocapture"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    while !ready.exists() {
        assert!(
            worker.0.try_wait().unwrap().is_none(),
            "Worker stopped before {phase}"
        );
        assert!(start.elapsed() < timeout, "Worker timed out before {phase}");
        thread::sleep(Duration::from_millis(5));
    }
    worker
}
