use std::fs;

use serde_json::{Value, json};

use super::{
    Reply, SHOW_OK, configured_project, count, db, initialized_project, invoke, serve, structured,
    success_stream, valid_draft, validate_schema,
};

#[test]
fn registered_providers_and_slot_preferences_round_trip_without_erasing_comments() {
    let project = initialized_project();
    let root = project.path();
    let config = root.join(".iroute/config.toml");
    fs::write(&config, "schema_version = 1\n# Keep this project comment\n").unwrap();
    for args in [
        &[
            "providers",
            "add",
            "ollama",
            "--id",
            "laptop",
            "--endpoint",
            "http://127.0.0.1:11434",
            "--scope",
            "project",
            "--json",
        ][..],
        &[
            "slots",
            "set",
            "architect",
            "--model",
            "laptop/one",
            "--fallback",
            "laptop/two",
            "--json",
        ],
        &[
            "slots",
            "set",
            "executor",
            "--model",
            "laptop/two",
            "--json",
        ],
        &[
            "slots",
            "set",
            "worker",
            "--model",
            "laptop/three",
            "--json",
        ],
        &["slots", "set", "scout", "--model", "laptop/four", "--json"],
        &["profiles", "use", "economy", "--scope", "project", "--json"],
        &["effort", "set", "high", "--scope", "project", "--json"],
    ] {
        structured(&invoke(root, args), 0);
    }
    let data = structured(&invoke(root, &["config", "show", "--json"]), 0);
    let config_value = &data["data"]["config"];
    validate_schema("config", config_value);
    assert_eq!(
        config_value["slots"]["architect"]["fallback"],
        json!(["laptop/two"])
    );
    assert_eq!(config_value["slots"]["scout"]["model"], "laptop/four");
    assert_eq!(config_value["execution"]["effort"], "high");
    assert_eq!(config_value["execution"]["profile"], "economy");
    assert_eq!(config_value["execution"]["reasoning"], "auto");
    assert!(
        fs::read_to_string(config)
            .unwrap()
            .contains("# Keep this project comment")
    );
    structured(&invoke(root, &["slots", "reset", "architect", "--json"]), 0);
    let slots = structured(&invoke(root, &["slots", "list", "--json"]), 0);
    assert_eq!(slots["data"]["slots"]["architect"]["model"], "auto");
    assert_eq!(slots["data"]["slots"]["executor"]["model"], "laptop/two");
    structured(
        &invoke(
            root,
            &[
                "providers",
                "remove",
                "laptop",
                "--scope",
                "project",
                "--json",
            ],
        ),
        0,
    );
    let providers = structured(&invoke(root, &["providers", "list", "--json"]), 0);
    assert_eq!(providers["data"]["providers"], json!([]));
}

#[test]
fn catalog_discovers_local_models_and_filters_by_observed_capability() {
    let mock = serve(vec![
        Reply::status(
            "/api/tags",
            200,
            r#"{"models":[{"name":"a:latest"},{"name":"b:latest"},{"name":"cloud:latest","remote_host":"https://example.org"}]}"#,
        ),
        Reply::show(
            r#"{"capabilities":["completion","tools"],"model_info":{"example.context_length":8192}}"#,
        ),
        Reply::show(r#"{"capabilities":["embedding"]}"#),
        Reply::show(
            r#"{"capabilities":["completion","tools"],"model_info":{"example.context_length":8192}}"#,
        ),
    ]);
    let project = configured_project(mock.port, "");
    let root = project.path();
    let result = structured(
        &invoke(
            root,
            &[
                "models",
                "list",
                "--provider",
                "ollama",
                "--capability",
                "tools",
                "--json",
            ],
        ),
        0,
    );
    let models = result["data"]["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "ollama/a:latest");
    assert_eq!(models[0]["capabilities"]["context_tokens"], 8192);
    let result = structured(
        &invoke(root, &["models", "show", "ollama/a:latest", "--json"]),
        0,
    );
    assert_eq!(result["data"]["capabilities"]["source"], "discovered");
    assert_eq!(mock.finish().len(), 4);
}

#[test]
fn explicit_slot_falls_back_before_dispatch_and_records_why() {
    let mock = serve(vec![
        Reply::status("/api/show", 404, "{}"),
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), Some((22, 12)))),
    ]);
    let project = configured_project(
        mock.port,
        "[slots.scout]\nmodel = 'ollama/missing'\nfallback = ['ollama/test-model']\n",
    );
    let root = project.path();
    let result = structured(
        &invoke(
            root,
            &[
                "run",
                "Draft a report",
                "--slot",
                "scout",
                "--effort",
                "low",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(result["data"]["result"]["executor"]["slot"], "scout");
    assert_eq!(result["data"]["result"]["executor"]["model"], "test-model");
    let requests = mock.finish();
    assert_eq!(requests[0]["model"], "missing");
    assert_eq!(requests[1]["model"], "test-model");
    assert_eq!(requests[2]["options"]["num_predict"], 512);
    let payload: String = db(root)
        .query_row(
            "SELECT payload_json FROM journal_events WHERE event_type = 'model.started'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["routing"]["reason"], "eligible_fallback");
    assert_eq!(payload["routing"]["skipped"], 1);
}

#[test]
fn automatic_slots_rank_discovered_models_stably_and_manual_never_falls_back() {
    let mock = serve(vec![
        Reply::status(
            "/api/tags",
            200,
            r#"{"models":[{"name":"z-last"},{"name":"test-model"}]}"#,
        ),
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), None)),
    ]);
    let project = configured_project(
        mock.port,
        "[slots.executor]\nmodel = 'auto'\nfallback = ['ollama/z-last']\n",
    );
    let root = project.path();
    let result = structured(
        &invoke(
            root,
            &[
                "--profile",
                "economy",
                "run",
                "Draft a report",
                "--slot",
                "executor",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(result["data"]["result"]["executor"]["model"], "test-model");
    assert_eq!(mock.finish()[1]["model"], "test-model");

    let mock = serve(vec![Reply::status("/api/show", 404, "{}")]);
    let project = configured_project(
        mock.port,
        "[slots.scout]\nmodel = 'ollama/missing'\nfallback = ['ollama/test-model']\n",
    );
    let error = structured(
        &invoke(
            project.path(),
            &[
                "--profile",
                "manual",
                "run",
                "Draft",
                "--slot",
                "scout",
                "--json",
            ],
        ),
        3,
    );
    assert_eq!(error["error"]["code"], "invalid_model");
    assert_eq!(mock.finish().len(), 1);
    assert_eq!(count(&db(project.path()), "step_intents"), 0);
}

#[test]
fn tool_executes_offline_even_with_strict_local_only() {
    let project = initialized_project();
    let root = project.path();
    fs::write(root.join("input.txt"), "Alpha\nBeta\n").unwrap();
    let result = structured(
        &invoke(
            root,
            &[
                "--profile",
                "local-only",
                "run",
                "Inspect input",
                "--tool",
                "source-summary",
                "--input",
                "input.txt",
                "--json",
            ],
        ),
        0,
    );
    let result = &result["data"]["result"];
    validate_schema("task-result", result);
    assert_eq!(result["executor"]["kind"], "tool");
    assert_eq!(result["attempts"], 0);
    assert_eq!(result["usage"]["input_tokens"], 0);
    let events = super::records(&db(root), "SELECT event_type FROM journal_events");
    assert!(events.iter().any(|event| event == "tool.completed"));
    assert!(!events.iter().any(|event| event == "model.started"));
}

#[test]
fn optional_review_is_a_separate_budgeted_dependency_with_its_own_attribution() {
    let draft = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), Some((20, 10)))),
    ]);
    let review = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(json!({"accepted": true}), Some((30, 2)))),
    ]);
    let project = configured_project(
        draft.port,
        &format!(
            "[providers.review]\ntype = 'ollama'\nendpoint = 'http://127.0.0.1:{}'\n[slots.architect]\nmodel = 'review/test-model'\n",
            review.port
        ),
    );
    let root = project.path();
    let result = structured(
        &invoke(
            root,
            &[
                "run",
                "Draft a report",
                "--verify-with",
                "architect",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(result["data"]["result"]["executor"]["provider"], "ollama");
    assert_eq!(result["data"]["review"]["executor"]["provider"], "review");
    assert_eq!(result["data"]["review"]["usage"]["input_tokens"], 30);
    validate_schema("task-result", &result["data"]["result"]);
    let calls = draft.finish();
    assert_eq!(calls.len(), 2);
    let review_calls = review.finish();
    let review_input: Value =
        serde_json::from_str(review_calls[1]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(review_input["draft"]["summary"], valid_draft()["summary"]);
    let database = db(root);
    assert_eq!(
        super::task_states(&database),
        [
            "draft:completed",
            "model-review:completed",
            "report:completed"
        ]
    );
    let run_id = result["data"]["result"]["run_id"].as_str().unwrap();
    assert_eq!(
        structured(&invoke(root, &["resume", run_id, "--json"]), 0),
        result
    );
}

#[test]
fn review_respects_the_call_ceiling_and_can_block_publication() {
    let project = configured_project(1, "[budget]\nmax_model_calls = 1\n");
    let result = structured(
        &invoke(
            project.path(),
            &["run", "Draft", "--verify-with", "worker", "--json"],
        ),
        6,
    );
    assert_eq!(result["error"]["code"], "budget_exceeded");
    assert!(!project.path().join(".iroute/state.db").exists());

    let mock = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), None)),
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(json!({"accepted": false}), None)),
    ]);
    let project = configured_project(mock.port, "");
    let root = project.path();
    let result = structured(
        &invoke(root, &["run", "Draft", "--verify-with", "worker", "--json"]),
        5,
    );
    assert_eq!(result["error"]["code"], "incomplete_report");
    assert_eq!(
        super::task_states(&db(root)),
        ["draft:completed", "model-review:failed", "report:blocked"]
    );
    assert_eq!(count(&db(root), "artifacts"), 0);
    mock.finish();
}

#[test]
fn openai_requires_consent_trusted_registration_and_nonzero_budget() {
    let project = initialized_project();
    let root = project.path();
    fs::write(
        root.join(".iroute/config.toml"),
        r#"schema_version = 1
[providers.openai]
type = "openai-api"
[slots.worker]
model = "openai/example"
"#,
    )
    .unwrap();
    let denied = structured(&invoke(root, &["run", "Draft", "--json"]), 4);
    assert_eq!(denied["error"]["code"], "policy_denied");
    assert!(!root.join(".iroute/state.db").exists());
    for (args, exit, code) in [
        (
            &[
                "run",
                "Draft",
                "--allow-remote",
                "--budget-usd",
                "0",
                "--json",
            ][..],
            6,
            "budget_exceeded",
        ),
        (
            &["run", "Draft", "--allow-remote", "--json"][..],
            4,
            "policy_denied",
        ),
        (
            &[
                "run",
                "Draft",
                "--allow-remote",
                "--approval",
                "never",
                "--json",
            ][..],
            4,
            "policy_denied",
        ),
        (
            &["auth", "set-key", "openai", "--non-interactive", "--json"][..],
            4,
            "policy_denied",
        ),
    ] {
        assert_eq!(structured(&invoke(root, args), exit)["error"]["code"], code);
    }
    assert_eq!(count(&db(root), "step_intents"), 0);
}

#[test]
fn a_mixed_binding_can_select_local_fallback_without_cloud_consent() {
    let mock = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(valid_draft(), Some((19, 11)))),
    ]);
    let project = configured_project(
        mock.port,
        "[providers.openai]\ntype = 'openai-api'\n[slots.scout]\nmodel = 'openai/example'\nfallback = ['ollama/test-model']\n",
    );
    let result = structured(
        &invoke(
            project.path(),
            &["run", "Draft", "--slot", "scout", "--json"],
        ),
        0,
    );
    assert_eq!(result["data"]["result"]["executor"]["provider"], "ollama");
    assert_eq!(result["data"]["result"]["usage"]["billing_kind"], "local");
    assert_eq!(mock.finish().len(), 2);
}
