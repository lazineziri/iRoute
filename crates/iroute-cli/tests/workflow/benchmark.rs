use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{
    MODEL, Reply, SHOW_OK, configured_project, initialized_project, invoke, serve, structured,
    success_stream,
};

const SOURCE: &str = "The live buffer is blue.";

fn tags() -> Reply {
    Reply::status(
        "/api/tags",
        200,
        &json!({"models":[{"name":format!("{MODEL}:latest"),"digest":"a".repeat(64)}]}).to_string(),
    )
}

fn chat(summary: &str) -> Reply {
    Reply::chat(success_stream(
        json!({"summary":summary,"points":["The live buffer is blue."],"evidence":[{"line":1,"quote":SOURCE}]}),
        Some((23, 12)),
    ))
}

fn suite_reply(summary: &str) -> [Reply; 10] {
    [
        tags(),
        Reply::show(SHOW_OK),
        chat(summary),
        Reply::show(SHOW_OK),
        tags(),
        chat(summary),
        tags(),
        Reply::show(SHOW_OK),
        tags(),
        tags(),
    ]
}

fn fixtures(root: &Path) {
    fs::write(root.join("notes.txt"), SOURCE).unwrap();
    fs::write(root.join("suite.json"), json!({
        "schema_version":1,
        "cases":[{"id":"buffer", "goal":"Summarize the active buffer color.", "input":"notes.txt", "required":["blue"], "forbidden":["green"]}]
    }).to_string()).unwrap();
}

#[test]
fn benchmark_measures_identical_requests_and_compares_latest_project_reports() {
    let mock = serve(
        suite_reply(SOURCE)
            .into_iter()
            .chain(suite_reply("The buffer is green."))
            .collect(),
    );
    let project = configured_project(mock.port, "");
    let root = project.path();
    fixtures(root);
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    let args = [
        "benchmark",
        "run",
        "--suite",
        "suite.json",
        "--profiles",
        "economy",
        "--json",
    ];
    let first = structured(&invoke(&nested, &args), 0)["data"].clone();
    let second = structured(&invoke(root, &args), 0)["data"].clone();
    assert_eq!(first["report"]["revision_stable"], true);
    assert_eq!(first["report"]["trials"][0]["warm"]["inference_calls"], 0);
    assert_eq!(first["report"]["trials"][0]["cold"]["input_tokens"], 23);
    assert_eq!(first["report"]["trials"][0]["direct"]["output_tokens"], 12);
    assert_eq!(first["aggregates"][0]["verified"], 1);
    assert_eq!(first["aggregates"][2]["verified"], 1);
    assert_eq!(
        second["report"]["trials"][0]["warm"]["grade"]["forbidden_matched"],
        1
    );
    assert_eq!(second["aggregates"][2]["verified"], 0);
    assert!(second["aggregates"][2]["p95_ms"].is_null());
    let artifact_path = second["artifact_path"].as_str().unwrap();
    let artifact = fs::read_to_string(artifact_path).unwrap();
    assert!(!artifact.contains(SOURCE));
    assert!(!artifact.contains("Summarize the active buffer color."));
    let artifact: Value = serde_json::from_str(&artifact).unwrap();
    assert_eq!(artifact["report"], second["report"]);
    assert!(!root.join(".iroute/state.db").exists());

    let compared = structured(&invoke(&nested, &["benchmark", "compare", "--json"]), 0);
    assert_eq!(compared["data"]["first_id"], first["report"]["id"]);
    assert_eq!(compared["data"]["second_id"], second["report"]["id"]);
    let explicit = structured(
        &invoke(
            root,
            &[
                "benchmark",
                "compare",
                first["report"]["id"].as_str().unwrap(),
                second["report"]["id"].as_str().unwrap(),
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(explicit, compared);
    fs::write(artifact_path, "{}\n").unwrap();
    let rejected = structured(&invoke(root, &["benchmark", "compare", "--json"]), 7);
    assert_eq!(rejected["error"]["code"], "invalid_benchmark_report");

    let requests = mock.finish();
    assert_eq!(requests.len(), 20);
    assert_eq!(requests[2], requests[5]);
    assert_eq!(requests[12], requests[15]);
}

#[test]
fn benchmark_rejects_ineligible_cases_before_inference() {
    let project = configured_project(1, "");
    let root = project.path();
    fixtures(root);
    fs::write(root.join("notes.txt"), "ghp_fake_secret_marker").unwrap();
    let secret = structured(
        &invoke(
            root,
            &["benchmark", "run", "--suite", "suite.json", "--json"],
        ),
        4,
    );
    assert_eq!(secret["error"]["code"], "policy_denied");
    let policy = structured(
        &invoke(
            root,
            &[
                "--profile",
                "local-only",
                "benchmark",
                "run",
                "--suite",
                "smoke",
                "--profiles",
                "balanced",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(policy["error"]["code"], "policy_denied");
    let empty = initialized_project();
    let history = structured(
        &invoke(empty.path(), &["benchmark", "compare", "--json"]),
        2,
    );
    assert_eq!(history["error"]["code"], "benchmark_not_found");
    assert!(!root.join(".iroute/artifacts").exists());
}
