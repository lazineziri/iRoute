use std::{fs, path::Path};

use iroute_app::{
    ExecutionOverrides, ProjectPaths,
    execution::sessions::{self, StartSession},
};
use iroute_core::Effort;

use super::{initialized_project, invoke, structured};

fn run_local_tool(root: &Path) -> String {
    fs::write(root.join("notes.txt"), "Fixture notes.\n").unwrap();
    let result = structured(
        &invoke(
            root,
            &[
                "run",
                "Inspect notes",
                "--tool",
                "source-summary",
                "--input",
                "notes.txt",
                "--json",
            ],
        ),
        0,
    );
    result["data"]["result"]["run_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn setup_checks_and_project_permissions_respect_the_effective_ceiling() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let checked = structured(&invoke(root, &["setup", "--check", "--json"]), 0);
    assert_eq!(checked["data"]["initialized"], false);
    let guided = structured(&invoke(root, &["setup", "--json"]), 4);
    assert_eq!(guided["error"]["code"], "approval_required");
    assert!(!root.join(".iroute").exists());

    structured(&invoke(root, &["init", "--json"]), 0);
    let setting = structured(
        &invoke(
            root,
            &[
                "permissions",
                "set",
                "sandbox",
                "restricted-full-access",
                "--scope",
                "project",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(setting["data"]["effective"]["sandbox"], "workspace-write");
    assert!(
        setting["data"]["sandbox_sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| change["origin"]["scope"] == "policy")
    );
    let explain = structured(
        &invoke(root, &["permissions", "explain", "cargo-test", "--json"]),
        0,
    );
    assert_eq!(explain["data"]["requires_approval"], true);
    assert_eq!(explain["data"]["network"], false);
    let setting = structured(
        &invoke(
            root,
            &[
                "permissions",
                "set",
                "approval",
                "never",
                "--scope",
                "project",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(setting["data"]["effective"]["approval"], "never");
}

#[test]
fn task_commands_select_the_latest_project_run_and_render_dependencies() {
    let project = initialized_project();
    let root = project.path();
    let empty = structured(&invoke(root, &["tasks", "list", "--json"]), 0);
    assert!(empty["data"]["run_id"].is_null());
    assert!(!root.join(".iroute/state.db").exists());

    let run = run_local_tool(root);
    let listed = structured(&invoke(root, &["tasks", "list", "--json"]), 0);
    assert_eq!(listed["data"]["run_id"], run);
    assert_eq!(listed["data"]["tasks"][0]["kind"], "tool");
    assert_eq!(listed["data"]["tasks"][1]["status"], "completed");
    let details = structured(&invoke(root, &["tasks", "show", "report", "--json"]), 0);
    assert_eq!(details["data"]["task"]["dependencies"][0], "draft");
    let graph = invoke(root, &["tasks", "graph", "--format", "mermaid"]);
    assert!(graph.status.success());
    let graph = String::from_utf8(graph.stdout).unwrap();
    assert!(graph.contains("flowchart TD") && graph.contains("t0 --> t1"));
    let other = initialized_project();
    let missing = structured(
        &invoke(other.path(), &["tasks", "list", "--run", &run, "--json"]),
        2,
    );
    assert_eq!(missing["error"]["code"], "unknown_run");
}

#[test]
fn saved_sessions_restore_preferences_and_delete_only_project_session_metadata() {
    let project = initialized_project();
    let root = project.path();
    let paths = ProjectPaths::discover(Some(root), root).unwrap();
    let empty = structured(&invoke(root, &["sessions", "list", "--json"]), 0);
    assert!(empty["data"]["sessions"].as_array().unwrap().is_empty());
    assert!(!root.join(".iroute/state.db").exists());

    let active = sessions::open(&paths, StartSession::New).unwrap().unwrap();
    let id = active.id.clone();
    sessions::touch(
        &paths,
        &id,
        &ExecutionOverrides {
            effort: Some(Effort::Low),
            ..Default::default()
        },
    )
    .unwrap();
    let run = run_local_tool(root);
    sessions::link(&paths, &id, &run).unwrap();
    let active_delete = structured(
        &invoke(root, &["sessions", "delete", &id, "--confirm", "--json"]),
        7,
    );
    assert_eq!(active_delete["error"]["code"], "session_active");
    drop(active);

    let saved = structured(&invoke(root, &["sessions", "show", "--json"]), 0);
    assert_eq!(saved["data"]["id"], id);
    assert_eq!(saved["data"]["overrides"]["effort"], "low");
    assert_eq!(saved["data"]["runs"][0], run);
    let opened = sessions::open(&paths, StartSession::Resume(None))
        .unwrap()
        .unwrap();
    assert_eq!(opened.id, id);
    assert_eq!(opened.overrides.effort, Some(Effort::Low));
    drop(opened);

    let other = initialized_project();
    let missing = structured(
        &invoke(other.path(), &["sessions", "show", &id, "--json"]),
        2,
    );
    assert_eq!(missing["error"]["code"], "unknown_session");
    let refused = structured(&invoke(root, &["sessions", "delete", &id, "--json"]), 4);
    assert_eq!(refused["error"]["code"], "approval_required");
    structured(
        &invoke(root, &["sessions", "delete", &id, "--confirm", "--json"]),
        0,
    );
    let latest = structured(&invoke(root, &["reports", "show", "--json"]), 0);
    assert_eq!(latest["data"]["run_id"], run);
}

#[test]
fn paid_adapters_require_user_scope_official_endpoints_and_inference_consent() {
    let project = initialized_project();
    let root = project.path();
    let untrusted = structured(
        &invoke(
            root,
            &[
                "providers",
                "add",
                "anthropic",
                "--endpoint",
                "https://api.anthropic.com.example.invalid",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(untrusted["error"]["code"], "policy_denied");
    let project_scope = structured(
        &invoke(
            root,
            &[
                "providers",
                "add",
                "anthropic",
                "--scope",
                "project",
                "--json",
            ],
        ),
        2,
    );
    assert_eq!(project_scope["error"]["code"], "invalid_arguments");
    structured(
        &invoke(
            root,
            &[
                "providers",
                "add",
                "anthropic",
                "--auth",
                "api-key",
                "--json",
            ],
        ),
        0,
    );
    structured(
        &invoke(
            root,
            &[
                "slots",
                "set",
                "worker",
                "--model",
                "anthropic/claude-fixture",
                "--json",
            ],
        ),
        0,
    );
    let denied = structured(
        &invoke(root, &["run", "Draft a fixture report", "--json"]),
        4,
    );
    assert_eq!(denied["error"]["code"], "policy_denied");

    let invalid_image = structured(
        &invoke(
            root,
            &[
                "providers",
                "add",
                "ollama-isolated",
                "--image",
                "latest",
                "--json",
            ],
        ),
        2,
    );
    assert_eq!(invalid_image["error"]["code"], "invalid_provider");
    let denied_local = structured(
        &invoke(
            root,
            &[
                "--profile",
                "local-only",
                "run",
                "Draft a fixture report",
                "--allow-remote",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(denied_local["error"]["code"], "policy_denied");
}

#[test]
fn diagnostics_report_readiness_without_contacting_a_provider() {
    // The mock answers nothing: a diagnostic that contacted it would report
    // the provider as unreachable rather than unchecked.
    let mock = super::serve(vec![]);
    let project = super::configured_project(mock.port, "");
    for args in [
        &["status", "--json"][..],
        &["doctor", "--json"][..],
        &["setup", "--check", "--non-interactive", "--json"][..],
    ] {
        let output = structured(&invoke(project.path(), args), 0);
        let data = &output["data"];
        assert_eq!(data["initialized"], true);
        assert_eq!(data["providers"]["status"], "configured_unchecked");
        let readiness = &data["readiness"];
        assert_eq!(readiness["session_goal"], "unchecked", "{args:?}");
        assert_eq!(readiness["providers"][0]["id"], "ollama");
        assert_eq!(readiness["providers"][0]["state"], "unchecked");
        assert_eq!(readiness["remote_run"], false);
        assert_eq!(readiness["slots"][2]["position"], "worker");
        assert_eq!(readiness["slots"][2]["binding"], "ollama/test-model");
    }
    assert!(mock.finish().is_empty());
}
