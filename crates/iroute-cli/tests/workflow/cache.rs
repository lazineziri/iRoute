use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{
    MODEL, Reply, SHOW_OK, configured_project, count, db, invoke, serve, structured,
    success_stream, validate_schema,
};

const JSON_REPORTS: &str = "[reporting]\noutput_format = 'json'\n";
const BLUE: &str = "The buffer starts blue.";
const GREEN: &str = "The buffer starts green.";
const REV_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REV_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn revision(digest: &str) -> Reply {
    Reply::status(
        "/api/tags",
        200,
        &json!({"models": [{"name": format!("{MODEL}:latest"), "digest": digest}]}).to_string(),
    )
}

fn reply(quote: &str) -> Reply {
    Reply::chat(success_stream(
        json!({"summary": quote, "points": [quote], "evidence": [{"line": 1, "quote": quote}]}),
        Some((16, 9)),
    ))
}

fn cold(digest: &str, quote: &str) -> [Reply; 4] {
    [
        Reply::show(SHOW_OK),
        revision(digest),
        reply(quote),
        revision(digest),
    ]
}

fn cached_run(root: &Path) -> Value {
    structured(
        &invoke(
            root,
            &[
                "run",
                "Summarize the buffer",
                "--input",
                "notes.txt",
                "--reuse",
                "--json",
            ],
        ),
        0,
    )["data"]
        .clone()
}

#[test]
fn verified_reports_are_reused_without_inference_and_get_a_new_artifact() {
    let mock = serve(
        cold(REV_A, BLUE)
            .into_iter()
            .chain([Reply::show(SHOW_OK), revision(REV_A)])
            .collect(),
    );
    let project = configured_project(mock.port, JSON_REPORTS);
    let root = project.path();
    fs::write(root.join("notes.txt"), BLUE).unwrap();
    let first = cached_run(root);
    let warm = cached_run(root);
    assert!(first["result"]["cache"].is_null());
    let result = &warm["result"];
    validate_schema("task-result", result);
    let hit = &result["cache"];
    assert_eq!(hit["origin_run_id"], first["result"]["run_id"]);
    assert_ne!(result["run_id"], first["result"]["run_id"]);
    assert_eq!(result["usage"]["input_tokens"], 0);
    assert_eq!(result["usage"]["output_tokens"], 0);
    assert_eq!(result["attempts"], 0);
    let artifact: Value =
        serde_json::from_slice(&fs::read(warm["artifact_path"].as_str().unwrap()).unwrap())
            .unwrap();
    assert_eq!(artifact["cache"], *hit);
    assert_eq!(artifact["summary"], BLUE);
    assert_eq!(artifact["evidence"][0]["quote"], BLUE);
    let run_id = result["run_id"].as_str().unwrap();
    let connection = db(root);
    let inferred: i64 = connection
        .query_row(
            "SELECT count(*) FROM step_intents WHERE run_id=?1 AND step_id='model'",
            [run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(inferred, 0);
    assert_eq!(count(&connection, "cache_entries"), 1);
    assert_eq!(count(&connection, "artifacts"), 2);
    let key = hit["key"].as_str().unwrap();
    let info = structured(&invoke(root, &["cache", "inspect", key, "--json"]), 0);
    assert_eq!(info["data"]["run_id"], first["result"]["run_id"]);
    assert_eq!(info["data"]["active"], true);
    let stats = structured(&invoke(root, &["cache", "stats", "--json"]), 0);
    assert_eq!(stats["data"]["active_entries"], 1);
    let dry = structured(
        &invoke(
            root,
            &[
                "cache",
                "prune",
                "--older-than",
                "0s",
                "--dry-run",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(dry["data"]["entries"], 1);
    let denied = structured(
        &invoke(root, &["cache", "prune", "--older-than", "0s", "--json"]),
        4,
    );
    assert_eq!(denied["error"]["code"], "approval_required");
    assert_eq!(count(&connection, "cache_entries"), 1);
    assert_eq!(
        structured(&invoke(root, &["resume", run_id, "--json"]), 0)["data"],
        warm
    );
    assert_eq!(mock.finish().len(), 6);
}

#[test]
fn model_input_policy_expiry_and_artifact_changes_force_fresh_inference() {
    let mock = serve(
        cold(REV_A, BLUE)
            .into_iter()
            .chain(cold(REV_B, BLUE))
            .chain(cold(REV_B, GREEN))
            .chain(cold(REV_B, GREEN))
            .chain(cold(REV_B, GREEN))
            .chain(cold(REV_B, GREEN))
            .collect(),
    );
    let project = configured_project(mock.port, JSON_REPORTS);
    let root = project.path();
    fs::write(root.join("notes.txt"), BLUE).unwrap();
    let original = cached_run(root);
    let model_changed = cached_run(root);
    fs::write(root.join("notes.txt"), GREEN).unwrap();
    let source_changed = cached_run(root);
    fs::write(
        root.join(".iroute/config.local.toml"),
        "schema_version = 1\n[security]\nallowed_paths = ['notes.txt']\n",
    )
    .unwrap();
    let policy_changed = cached_run(root);
    let connection = db(root);
    connection
        .execute("UPDATE cache_entries SET created_ms=0, expires_ms=1", [])
        .unwrap();
    let expired = cached_run(root);
    assert_eq!(count(&connection, "cache_entries"), 1);
    fs::write(
        expired["artifact_path"].as_str().unwrap(),
        "modified artifact",
    )
    .unwrap();
    let tampered = cached_run(root);
    for run in [
        original,
        model_changed,
        source_changed,
        policy_changed,
        expired,
        tampered,
    ] {
        assert!(run["result"]["cache"].is_null());
        assert_eq!(run["result"]["attempts"], 1);
    }
    assert_eq!(mock.finish().len(), 24);
}

#[test]
fn copied_project_state_cannot_reuse_another_projects_entry() {
    let mock = serve(
        cold(REV_A, BLUE)
            .into_iter()
            .chain(cold(REV_A, BLUE))
            .collect(),
    );
    let first = configured_project(mock.port, JSON_REPORTS);
    let second = configured_project(mock.port, JSON_REPORTS);
    for project in [&first, &second] {
        fs::write(project.path().join("notes.txt"), BLUE).unwrap();
    }
    let first_run = cached_run(first.path());
    let artifact = Path::new(first_run["artifact_path"].as_str().unwrap());
    let first_root = first.path().canonicalize().unwrap();
    let copied_artifact = second
        .path()
        .join(artifact.strip_prefix(first_root).unwrap());
    fs::create_dir_all(copied_artifact.parent().unwrap()).unwrap();
    fs::copy(artifact, copied_artifact).unwrap();
    fs::copy(
        first.path().join(".iroute/state.db"),
        second.path().join(".iroute/state.db"),
    )
    .unwrap();
    let stats = structured(&invoke(second.path(), &["cache", "stats", "--json"]), 0);
    assert_eq!(stats["data"]["entries"], 0);
    assert!(cached_run(second.path())["result"]["cache"].is_null());
    assert_eq!(count(&db(second.path()), "cache_entries"), 2);
    assert_eq!(mock.finish().len(), 8);
}

#[test]
fn secret_markers_and_disabled_cache_do_not_admit_report_references() {
    let mock = serve(vec![
        Reply::show(SHOW_OK),
        reply(BLUE),
        Reply::show(SHOW_OK),
        reply(BLUE),
    ]);
    let project = configured_project(mock.port, JSON_REPORTS);
    let root = project.path();
    fs::write(
        root.join("notes.txt"),
        format!("{BLUE}\nghp_placeholder-fixture\n"),
    )
    .unwrap();
    cached_run(root);
    fs::write(root.join("notes.txt"), BLUE).unwrap();
    fs::write(
        root.join(".iroute/config.local.toml"),
        "schema_version = 1\n[cache]\nsensitive_policy = 'disabled'\n",
    )
    .unwrap();
    cached_run(root);
    assert_eq!(count(&db(root), "cache_entries"), 0);
    assert_eq!(mock.finish().len(), 4);
}
