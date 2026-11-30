use std::{fs, path::Path};

use serde_json::Value;

use super::{count, db, initialized_project, invoke, structured};

fn source_report(root: &Path, goal: &str) -> Value {
    structured(
        &invoke(
            root,
            &[
                "run",
                goal,
                "--tool",
                "source-summary",
                "--input",
                "notes.txt",
                "--json",
            ],
        ),
        0,
    )["data"]
        .clone()
}

#[test]
fn folder_history_has_an_empty_state_without_creating_a_journal() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let status = structured(&invoke(root, &["status", "--json"]), 0);
    assert_eq!(status["data"]["initialized"], false);
    assert_eq!(status["data"]["history"]["recent_days"], 30);
    assert!(status["data"]["history"]["latest_report"].is_null());
    assert_eq!(
        status["data"]["history"]["recent_runs"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let missing = structured(&invoke(root, &["reports", "show", "--json"]), 2);
    assert_eq!(missing["error"]["code"], "report_not_found");
    assert!(!root.join(".iroute").exists());
}

#[test]
fn latest_report_uses_the_project_journal_and_checks_its_immutable_contents() {
    let project = initialized_project();
    let root = project.path();
    fs::write(root.join("notes.txt"), "Original source.\n").unwrap();
    let first = source_report(root, "Earlier report");
    let first_id = first["result"]["run_id"].as_str().unwrap();
    {
        let connection = db(root);
        connection.execute(
            "UPDATE runs SET finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-31 days') WHERE id = ?1",
            [first_id],
        ).unwrap();
    }
    let only_report = structured(&invoke(root, &["reports", "show", "--latest", "--json"]), 0);
    assert_eq!(only_report["data"]["run_id"], first_id);
    fs::write(
        root.join(".iroute/config.local.toml"),
        "schema_version = 1\n[reporting]\noutput_format = 'json'\n",
    )
    .unwrap();
    let second = source_report(root, "Latest report");
    let second_id = second["result"]["run_id"].as_str().unwrap();
    fs::remove_file(root.join("notes.txt")).unwrap();
    let folder = root.join("src/deep");
    fs::create_dir_all(&folder).unwrap();

    let status = structured(&invoke(&folder, &["status", "--json"]), 0);
    assert_eq!(
        status["data"]["project"],
        root.canonicalize().unwrap().to_str().unwrap()
    );
    let history = &status["data"]["history"];
    assert_eq!(history["latest_report"]["run_id"], second_id);
    assert_eq!(history["recent_runs"].as_array().unwrap().len(), 1);
    assert_eq!(history["recent_runs"][0]["goal"], "Latest report");
    assert_eq!(history["older_runs"]["completed"], 1);

    let latest = structured(&invoke(&folder, &["reports", "show", "--json"]), 0);
    assert_eq!(latest["data"]["run_id"], second_id);
    assert_eq!(latest["data"]["media_type"], "application/json");
    assert_eq!(latest["data"]["result"], second["result"]);
    let artifact = Path::new(second["artifact_path"].as_str().unwrap());
    assert_eq!(
        latest["data"]["content"],
        fs::read_to_string(artifact).unwrap()
    );
    let archived = structured(
        &invoke(&folder, &["reports", "show", "--run", first_id, "--json"]),
        0,
    );
    assert_eq!(archived["data"]["media_type"], "text/markdown");
    assert_eq!(archived["data"]["goal"], "Earlier report");
    assert_eq!(count(&db(root), "runs"), 2);

    let other = initialized_project();
    fs::copy(
        root.join(".iroute/state.db"),
        other.path().join(".iroute/state.db"),
    )
    .unwrap();
    let isolated = structured(
        &invoke(
            other.path(),
            &["reports", "show", "--run", second_id, "--json"],
        ),
        2,
    );
    assert_eq!(isolated["error"]["code"], "report_not_found");

    fs::write(artifact, "Altered report.\n").unwrap();
    let rejected = structured(
        &invoke(&folder, &["reports", "show", "--latest", "--json"]),
        7,
    );
    assert_eq!(rejected["error"]["code"], "effect_conflict");
    assert_eq!(rejected["error"]["run_id"], second_id);
}
