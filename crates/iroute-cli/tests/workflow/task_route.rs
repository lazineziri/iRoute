use std::fs;

use serde_json::{Value, json};

use super::{
    MODEL, Reply, SHOW_OK, configured_project, count, db, initialized_project, invoke, serve,
    structured, success_stream, task_states, valid_draft, validate_schema,
};

const REVIEW_GOAL: &str = "Review the notes design";
const RISKY_GOAL: &str = "Summarize the auth notes";

/// Config for a second Ollama provider named `review`, with the given slot
/// pinned to its model.
fn second(port: u16, slot: &str) -> String {
    format!(
        "[providers.review]\ntype = 'ollama'\nendpoint = 'http://127.0.0.1:{port}'\n[slots.{slot}]\nmodel = 'review/{MODEL}'\n"
    )
}

/// Config that binds the given slots to an API model, which a run without
/// `--allow-remote` may not use.
fn remote(slots: &[&str]) -> String {
    let mut config = String::from("[providers.openai]\ntype = 'openai-api'\n");
    for slot in slots {
        config.push_str(&format!("[slots.{slot}]\nmodel = 'openai/example'\n"));
    }
    config
}

fn draft() -> Vec<Reply> {
    vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), Some((20, 10)))),
    ]
}

fn verdict(accepted: bool) -> Vec<Reply> {
    vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(json!({"accepted": accepted}), Some((30, 2)))),
    ]
}

fn run(root: &std::path::Path, args: &[&str]) -> Value {
    structured(&invoke(root, args), 0)["data"].clone()
}

#[test]
fn summary_goal_uses_the_worker_at_low_effort() {
    let mock = serve(draft());
    let project = configured_project(mock.port, "");
    let data = run(project.path(), &["run", "Summarize the notes", "--json"]);
    assert_eq!(
        data["task_route"],
        json!({
            "label": "summary", "rule": "summary", "complexity": 1, "risk": "low",
            "slot": "worker", "effort": "low", "provider": "ollama", "model": MODEL,
        })
    );
    assert!(data.get("review").is_none());
    validate_schema("task-result", &data["result"]);
    assert_eq!(mock.finish()[1]["options"]["num_predict"], 512);
}

#[test]
fn review_goal_uses_the_architect_slot() {
    let worker = serve(vec![]);
    let architect = serve(draft());
    let project = configured_project(worker.port, &second(architect.port, "architect"));
    let root = project.path();
    let response = structured(&invoke(root, &["run", REVIEW_GOAL, "--json"]), 0);
    let data = &response["data"];
    assert_eq!(data["result"]["executor"]["provider"], "review");
    assert_eq!(data["result"]["executor"]["slot"], "architect");
    assert_eq!(data["task_route"]["slot"], "architect");
    assert_eq!(data["task_route"]["effort"], "high");
    assert_eq!(data["task_route"]["rule"], "review");
    assert_eq!(architect.finish()[1]["options"]["num_predict"], 1536);
    assert!(worker.finish().is_empty());
    let run_id = data["result"]["run_id"].as_str().unwrap();
    assert_eq!(
        structured(&invoke(root, &["resume", run_id, "--json"]), 0),
        response
    );
}

#[test]
fn slot_flag_keeps_the_slot_but_not_the_effort() {
    let mock = serve(draft());
    let project = configured_project(mock.port, "");
    let data = run(
        project.path(),
        &["run", REVIEW_GOAL, "--slot", "worker", "--json"],
    );
    assert_eq!(data["result"]["executor"]["provider"], "ollama");
    assert_eq!(data["task_route"]["slot"], "worker");
    assert_eq!(data["task_route"]["effort"], "high");
    assert_eq!(mock.finish()[1]["options"]["num_predict"], 1536);
}

#[test]
fn manual_profile_keeps_the_worker_and_adds_no_check() {
    let mock = serve(draft());
    let project = configured_project(mock.port, "");
    let data = run(
        project.path(),
        &["--profile", "manual", "run", REVIEW_GOAL, "--json"],
    );
    assert_eq!(data["task_route"]["slot"], "worker");
    assert!(data.get("review").is_none());
    mock.finish();

    let mock = serve(draft());
    let project = configured_project(mock.port, "");
    let data = run(
        project.path(),
        &["--profile", "manual", "run", RISKY_GOAL, "--json"],
    );
    assert_eq!(data["task_route"]["risk"], "high");
    assert!(data["task_route"].get("checked_by").is_none());
    assert!(data.get("review").is_none());
    assert_eq!(mock.finish().len(), 2);
}

#[test]
fn explicit_effort_wins() {
    let mock = serve(draft());
    let project = configured_project(mock.port, "");
    let data = run(
        project.path(),
        &[
            "--effort",
            "low",
            "run",
            REVIEW_GOAL,
            "--slot",
            "worker",
            "--json",
        ],
    );
    assert_eq!(data["task_route"]["effort"], "low");
    assert_eq!(mock.finish()[1]["options"]["num_predict"], 512);
}

#[test]
fn high_risk_goal_is_checked_by_a_second_model() {
    let worker = serve(draft());
    let architect = serve(verdict(true));
    let project = configured_project(worker.port, &second(architect.port, "architect"));
    let root = project.path();
    let response = structured(&invoke(root, &["run", RISKY_GOAL, "--json"]), 0);
    let data = &response["data"];
    assert_eq!(data["result"]["executor"]["provider"], "ollama");
    assert_eq!(data["review"]["executor"]["provider"], "review");
    assert_eq!(
        data["task_route"],
        json!({
            "label": "summary", "rule": "summary", "complexity": 2, "risk": "high",
            "slot": "worker", "effort": "low", "provider": "ollama", "model": MODEL,
            "checked_by": "architect",
        })
    );
    assert_eq!(
        task_states(&db(root)),
        [
            "draft:completed",
            "model-review:completed",
            "report:completed"
        ]
    );
    worker.finish();
    architect.finish();
    let run_id = data["result"]["run_id"].as_str().unwrap();
    assert_eq!(
        structured(&invoke(root, &["resume", run_id, "--json"]), 0),
        response
    );
}

#[test]
fn rejected_high_risk_draft_blocks_the_report() {
    let worker = serve(draft());
    let architect = serve(verdict(false));
    let project = configured_project(worker.port, &second(architect.port, "architect"));
    let root = project.path();
    let result = structured(&invoke(root, &["run", RISKY_GOAL, "--json"]), 5);
    assert_eq!(result["error"]["code"], "incomplete_report");
    assert_eq!(count(&db(root), "artifacts"), 0);
    assert_eq!(
        task_states(&db(root)),
        ["draft:completed", "model-review:failed", "report:blocked"]
    );
}

#[test]
fn high_risk_goal_needs_a_two_call_budget() {
    let project = configured_project(1, "[budget]\nmax_model_calls = 1\n");
    let result = structured(&invoke(project.path(), &["run", RISKY_GOAL, "--json"]), 6);
    assert_eq!(result["error"]["code"], "budget_exceeded");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("high risk"), "{message}");
    assert!(message.contains("two-call budget"), "{message}");
    assert!(!project.path().join(".iroute/state.db").exists());
}

#[test]
fn reuse_runs_without_the_check() {
    let quote = "The auth notes are short.";
    let revision = || {
        Reply::status(
            "/api/tags",
            200,
            &json!({"models": [{"name": format!("{MODEL}:latest"), "digest": "a".repeat(64)}]})
                .to_string(),
        )
    };
    let mock = serve(vec![
        Reply::show(SHOW_OK),
        revision(),
        Reply::chat(success_stream(
            json!({"summary": quote, "points": [quote], "evidence": [{"line": 1, "quote": quote}]}),
            Some((16, 9)),
        )),
        revision(),
    ]);
    let project = configured_project(mock.port, "[reporting]\noutput_format = 'json'\n");
    let root = project.path();
    fs::write(root.join("notes.txt"), quote).unwrap();
    let data = run(
        root,
        &[
            "run",
            RISKY_GOAL,
            "--input",
            "notes.txt",
            "--reuse",
            "--json",
        ],
    );
    assert_eq!(data["task_route"]["risk"], "high");
    assert!(data["task_route"].get("checked_by").is_none());
    assert_eq!(data["task_route"]["unchecked"], "reuse");
    assert!(data.get("review").is_none());
    assert_eq!(
        task_states(&db(root)),
        ["draft:completed", "report:completed"]
    );
    mock.finish();
}

#[test]
fn single_model_checks_its_own_draft() {
    let mock = serve(
        draft()
            .into_iter()
            .chain([Reply::status(
                "/api/tags",
                200,
                &json!({"models": [{"name": MODEL}]}).to_string(),
            )])
            .chain(verdict(true))
            .collect(),
    );
    let project = configured_project(mock.port, "");
    let data = run(project.path(), &["run", RISKY_GOAL, "--json"]);
    assert_eq!(data["review"]["executor"]["model"], MODEL);
    assert_eq!(data["review"]["executor"]["slot"], "architect");
    assert_eq!(mock.finish().len(), 5);
}

#[test]
fn plan_records_the_decision() {
    let project = initialized_project();
    let plan = run(project.path(), &["plan", RISKY_GOAL, "--json"]);
    validate_schema("task-plan", &plan);
    assert_eq!(plan["effort"], "low");
    let task = |id: &str| {
        plan["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["id"] == id)
            .unwrap_or_else(|| panic!("no {id} task"))
            .clone()
    };
    let draft = task("draft");
    assert_eq!(draft["preferred_slot"], "worker");
    assert_eq!(draft["complexity"], 2);
    assert_eq!(draft["risk"], "high");
    assert!(
        draft["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("route-rule:summary"))
    );
    let review = task("model-review");
    assert_eq!(review["preferred_slot"], "architect");
    assert!(
        review["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("independent-model"))
    );

    let plain = run(project.path(), &["plan", "Draft a report", "--json"]);
    assert_eq!(plain["effort"], "medium");
    assert_eq!(plain["tasks"].as_array().unwrap().len(), 2);
}

#[cfg(unix)]
#[test]
fn single_pass_review_uses_the_architect_slot() {
    let worker = serve(vec![]);
    let architect = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(
            json!({
                "summary": "Review of the selected sources.",
                "findings": [
                    {"point": "Document the limit.", "line": 1},
                    {"point": "The entry point has no behavior.", "line": 3},
                ],
            }),
            Some((30, 20)),
        )),
    ]);
    let project = configured_project(worker.port, &second(architect.port, "architect"));
    let root = project.path();
    super::repository::git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("src/auth.rs"),
        "const LIMIT: u32 = 9;\nconst DEFAULT: u32 = 5;\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    super::repository::git(root, &["add", "--", "src/auth.rs", "src/main.rs"]);
    let data = run(root, &["review", "src", "--json"]);
    assert_eq!(data["result"]["executor"]["provider"], "review");
    assert_eq!(data["task_route"]["rule"], "review");
    assert_eq!(data["task_route"]["slot"], "architect");
    assert!(data.get("review").is_none());
    architect.finish();
    assert!(worker.finish().is_empty());
}

#[test]
fn text_output_shows_the_task_and_route() {
    let mock = serve(draft());
    let project = configured_project(mock.port, "");
    let output = invoke(project.path(), &["run", "Summarize the notes"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.starts_with(
            "Task   summary - complexity 1 - risk low\nRoute  worker -> ollama/test-model - effort low\nVerified report for run-"
        ),
        "{text}"
    );
    mock.finish();
}

#[test]
fn text_output_says_when_the_same_model_checked_its_own_draft() {
    let mock = serve(
        draft()
            .into_iter()
            .chain([Reply::status(
                "/api/tags",
                200,
                &json!({"models": [{"name": MODEL}]}).to_string(),
            )])
            .chain(verdict(true))
            .collect(),
    );
    let project = configured_project(mock.port, "");
    let output = invoke(project.path(), &["run", RISKY_GOAL]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("- effort low - checked by architect (same model)\n"),
        "{text}"
    );
    mock.finish();
}

#[test]
fn verify_with_naming_the_task_s_slot_leaves_the_draft_on_the_worker() {
    let worker = serve(draft());
    let architect = serve(verdict(true));
    let project = configured_project(worker.port, &second(architect.port, "architect"));
    let data = run(
        project.path(),
        &["run", REVIEW_GOAL, "--verify-with", "architect", "--json"],
    );
    assert_eq!(data["result"]["executor"]["provider"], "ollama");
    assert_eq!(data["review"]["executor"]["provider"], "review");
    assert_eq!(data["task_route"]["label"], "review");
    assert_eq!(data["task_route"]["slot"], "worker");
    assert_eq!(data["task_route"]["checked_by"], "architect");
    worker.finish();
    architect.finish();
}

#[test]
fn a_task_slot_the_run_may_not_use_leaves_the_goal_on_the_worker() {
    let worker = serve(draft());
    let project = configured_project(worker.port, &remote(&["architect"]));
    let data = run(project.path(), &["run", REVIEW_GOAL, "--json"]);
    assert_eq!(data["result"]["executor"]["provider"], "ollama");
    assert_eq!(data["task_route"]["label"], "review");
    assert_eq!(data["task_route"]["slot"], "worker");
    assert_eq!(data["task_route"]["effort"], "high");
    worker.finish();
}

#[test]
fn the_check_moves_to_a_slot_the_run_may_use() {
    let worker = serve(draft());
    let executor = serve(verdict(true));
    let extra = format!(
        "{}{}",
        second(executor.port, "executor"),
        remote(&["architect"])
    );
    let project = configured_project(worker.port, &extra);
    let data = run(project.path(), &["run", RISKY_GOAL, "--json"]);
    assert_eq!(data["result"]["executor"]["provider"], "ollama");
    assert_eq!(data["review"]["executor"]["provider"], "review");
    assert_eq!(data["task_route"]["checked_by"], "executor");
    worker.finish();
    executor.finish();
}

#[test]
fn the_drafting_slot_checks_when_no_other_slot_may_be_used() {
    let mock = serve(draft().into_iter().chain(verdict(true)).collect());
    let project = configured_project(mock.port, &remote(&["architect", "executor"]));
    let output = invoke(project.path(), &["run", RISKY_GOAL]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("- effort low - checked by worker (same model)\n"),
        "{text}"
    );
    mock.finish();
}
