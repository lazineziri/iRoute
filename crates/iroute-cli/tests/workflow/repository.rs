use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

use serde_json::{Value, json};

use super::{
    Reply, SHOW_OK, configured_project, count, db, invoke, serve, structured, success_stream,
    validate_schema,
};

pub(super) fn git(root: &Path, args: &[&str]) {
    let result = Command::new("/usr/bin/git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn repo(root: &Path) {
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("src/auth.rs"),
        "const LIMIT: u32 = 9;\nconst DEFAULT: u32 = 5;\n",
    )
    .unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        root.join("src/credential.txt"),
        "sk-proj-fixture-credential",
    )
    .unwrap();
    fs::write(root.join("src/untracked.rs"), "untracked source").unwrap();
    fs::write(root.join("README.md"), "outside selected scope").unwrap();
    fs::write(root.join(".env"), "local private setting").unwrap();
    symlink(root.join(".env"), root.join("src/link.rs")).unwrap();
    git(
        root,
        &[
            "add",
            "--",
            "src/auth.rs",
            "src/main.rs",
            "src/link.rs",
            "src/credential.txt",
            ".env",
            "README.md",
        ],
    );
}

#[test]
fn repository_review_verifies_citations_and_records_actual_git_coverage() {
    let mock = serve(vec![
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
    // A review runs on the architect slot, pinned here to the same model.
    let project = configured_project(
        mock.port,
        "[reporting]\noutput_format = 'json'\n[slots.architect]\nmodel = 'ollama/test-model'\n",
    );
    let root = project.path();
    repo(root);
    let output = invoke(
        &root.join("src"),
        &[
            "review",
            "src",
            "--focus",
            "security",
            "--output",
            "review.json",
            "--json",
        ],
    );
    let result = structured(&output, 0);
    let artifact: Value =
        serde_json::from_slice(&fs::read(root.join("review.json")).unwrap()).unwrap();
    assert_eq!(artifact["repository"]["focus"], "security");
    assert_eq!(artifact["repository"]["tracked_files"], 4);
    assert_eq!(artifact["repository"]["selected_files"], 2);
    assert_eq!(artifact["repository"]["omitted_files"], 2);
    assert_eq!(artifact["findings"][0]["evidence"]["path"], "src/auth.rs");
    assert_eq!(artifact["findings"][0]["evidence"]["line"], 1);
    assert_eq!(
        artifact["findings"][0]["evidence"]["quote"],
        "const LIMIT: u32 = 9;"
    );
    assert_eq!(artifact["findings"][1]["evidence"]["path"], "src/main.rs");
    assert_eq!(artifact["findings"][1]["evidence"]["line"], 1);
    let plan: String = db(root)
        .query_row("SELECT plan_json FROM plans", [], |row| row.get(0))
        .unwrap();
    let plan: Value = serde_json::from_str(&plan).unwrap();
    validate_schema("task-plan", &plan);
    assert_eq!(plan["tasks"][0]["inputs"].as_array().unwrap().len(), 2);

    let requests = mock.finish();
    let raw = requests[1]["messages"][1]["content"].as_str().unwrap();
    for marker in [
        "untracked source",
        "local private setting",
        "outside selected scope",
        "fixture-credential",
    ] {
        assert!(!raw.contains(marker));
    }
    let prompt: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(prompt["input_files"][1]["path"], "src/main.rs");
    assert_eq!(prompt["input_files"][1]["lines"][0]["evidence_line"], 3);
    assert_eq!(
        requests[1]["format"]["properties"]["findings"]["items"]["properties"]["line"]["enum"],
        json!([1, 2, 3]),
    );

    let id = result["data"]["result"]["run_id"].as_str().unwrap();
    assert_eq!(
        structured(&invoke(root, &["resume", id, "--json"]), 0),
        result
    );
    fs::write(root.join("src/main.rs"), "fn main() { let _ = 42; }\n").unwrap();
    let error = structured(&invoke(root, &["resume", id, "--json"]), 4);
    assert_eq!(error["error"]["code"], "stale_source");
}

#[test]
fn repository_rejects_a_finding_without_a_valid_citation() {
    for finding in [
        json!({"point": "Point B"}),
        json!({"point": "Point B", "line": 3}),
    ] {
        let mock = serve(vec![
            Reply::show(SHOW_OK),
            Reply::chat(success_stream(
                json!({"summary": "Review", "findings": [{"point": "Point A", "line": 1}, finding]}),
                None,
            )),
        ]);
        // A review runs on the architect slot, pinned here to the same model.
        let project = configured_project(
            mock.port,
            "[slots.architect]\nmodel = 'ollama/test-model'\n",
        );
        let root = project.path();
        repo(root);
        let result = structured(&invoke(root, &["review", "src/auth.rs", "--json"]), 5);
        assert_eq!(result["error"]["code"], "incomplete_report");
        assert_eq!(count(&db(root), "artifacts"), 0);
        mock.finish();
    }
}

#[test]
fn unsafe_or_untracked_review_paths_stop_before_inference() {
    let project = configured_project(1, "");
    let root = project.path();
    repo(root);
    for (path, exit, code) in [
        ("../", 4, "policy_denied"),
        ("src/link.rs", 4, "policy_denied"),
        ("src/untracked.rs", 2, "no_review_sources"),
    ] {
        let result = structured(&invoke(root, &["review", path, "--json"]), exit);
        assert_eq!(result["error"]["code"], code);
    }
    assert!(!root.join(".iroute/state.db").exists());
}

#[test]
fn repository_preview_lists_coverage_and_respects_redaction_without_state() {
    let project = configured_project(1, "[reporting]\nredact_paths = true\n");
    let root = project.path();
    repo(root);
    let result = structured(&invoke(root, &["review", "src", "--preview", "--json"]), 0);
    let data = &result["data"];
    assert!(data["scope"].is_null());
    assert_eq!(data["tracked_files"], 4);
    assert_eq!(data["selected_files"], 2);
    assert_eq!(data["omitted_files"], 2);
    assert_eq!(data["excerpted_files"], 0);
    assert_eq!(data["files"][0]["path"], "source-1");
    assert_eq!(data["files"][0]["sha256"].as_str().unwrap().len(), 64);
    assert!(!root.join(".iroute/state.db").exists());
}

#[test]
fn batched_review_command_writes_a_redacted_markdown_report() {
    let mock = serve(vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(
            json!({
                "summary": "Review of the fixture.",
                "findings": [{"point": "Document the limit.", "line": 1}],
            }),
            None,
        )),
    ]);
    let project = configured_project(mock.port, "[reporting]\nredact_paths = true\n");
    let root = project.path();
    repo(root);
    let result = structured(&invoke(root, &["review", "src", "--batched", "--json"]), 0);
    assert_eq!(result["data"]["result"]["attempts"], 1);
    assert_eq!(result["data"]["result"]["usage"]["source"], "unknown");
    let artifact = fs::read_to_string(result["data"]["artifact_path"].as_str().unwrap()).unwrap();
    assert!(artifact.contains("2 source ranges across 2 Git-tracked files"));
    assert!(artifact.contains("### Source ranges"));
    assert!(artifact.contains(r"source\-1 · lines 1–2"));
    assert!(!artifact.contains("auth"));
    let requests = mock.finish();
    let prompt = requests[1]["messages"][1]["content"].as_str().unwrap();
    assert!(!prompt.contains("src/auth.rs"));
}
