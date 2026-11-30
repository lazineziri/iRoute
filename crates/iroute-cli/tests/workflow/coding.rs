use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{count, db, invoke, records, repository::git, structured};

const TARGET: &str = "export function compute() {\n  return 5;\n}\n";
const TEST: &str = "import { compute } from './core';\ncompute();\n";

fn project(root: &Path) {
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/core.ts"), TARGET).unwrap();
    fs::write(root.join("src/core.test.ts"), TEST).unwrap();
    fs::write(
        root.join("src/unrelated.ts"),
        "const unrelated = 'unrelated source marker';\n",
    )
    .unwrap();
}

fn code(root: &Path, args: &[&str]) -> Value {
    let mut command = vec!["code", "--json"];
    command.extend(args);
    structured(&invoke(root, &command), 0)["data"].clone()
}

fn error(root: &Path, args: &[&str], exit: i32, code: &str) {
    let mut command = vec!["code", "--json"];
    command.extend(args);
    assert_eq!(
        structured(&invoke(root, &command), exit)["error"]["code"],
        code
    );
}

#[test]
fn explains_a_line_and_previews_a_schema_valid_plan_without_writes() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root);
    let explain = code(
        &root.join("src"),
        &[
            "explain",
            "--target",
            "src/core.ts:2",
            "--profile",
            "local-only",
        ],
    );
    assert_eq!(explain["target"]["name"], "compute");
    assert_eq!(explain["excerpts"][0]["start_line"], 2);
    assert!(
        explain["excerpts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("return 5")
    );
    assert!(!explain.to_string().contains("unrelated source marker"));
    assert!(!explain.to_string().contains("src/unrelated.ts"));
    assert!(
        explain["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["relation"] == "tests")
    );

    let plan = code(root, &["plan", "Change computation", "--target", "compute"]);
    assert_eq!(plan["task"]["scope"]["write_paths"], json!(["src/core.ts"]));
    assert_eq!(
        plan["task"]["scope"]["read_paths"],
        json!(["src/core.test.ts", "src/core.ts"])
    );
    assert_eq!(plan["baseline"]["dirty"], true);
    assert_eq!(plan["baseline"]["checks"], "not_run");
    assert_eq!(
        plan["verification_paths"],
        json!(["src/core.test.ts", "src/core.ts"])
    );
    assert_eq!(plan["steps"][1]["dependencies"], json!(["baseline"]));
    if let Some(contents) =
        super::spec_fixture("iroute-2.0-spec 2", "schemas/coding-task.schema.json")
    {
        let schema: Value = serde_json::from_str(&contents).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&plan["task"])
            .unwrap();
    }
    assert!(!root.join(".iroute").exists());
    assert!(!root.join(".gitignore").exists());
    assert_eq!(
        fs::read_to_string(root.join("src/core.ts")).unwrap(),
        TARGET
    );
}

#[test]
fn checks_the_latest_saved_plan_and_rejects_changed_or_tampered_snapshots() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root);
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=iRoute",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Fixture",
        ],
    );
    error(root, &["plan", "--check"], 2, "coding_plan_not_found");
    let narrow = code(
        root,
        &[
            "plan",
            "Inspect computation",
            "--target",
            "compute",
            "--read-only",
            "--save",
            "--read-scope",
            "src/core.ts",
        ],
    );
    let narrow_id = narrow["task"]["task_id"].as_str().unwrap();
    assert_eq!(narrow["task"]["scope"]["write_paths"], json!([]));
    assert_eq!(narrow["baseline"]["dirty"], false);
    assert!(
        narrow["baseline"]["head"]
            .as_str()
            .is_some_and(|head| head.len() >= 40)
    );
    assert_eq!(code(root, &["plan", "--check"])["plan_id"], narrow_id);
    let broad = code(
        root,
        &[
            "plan",
            "Change computation",
            "--target",
            "compute",
            "--save",
        ],
    );
    assert_eq!(
        code(root, &["plan", "--check"])["plan_id"],
        broad["task"]["task_id"]
    );
    let state = db(root);
    assert_eq!(count(&state, "plans"), 2);
    assert_eq!(count(&state, "runs"), 0);
    assert!(
        records(&state, "SELECT plan_json FROM plans")
            .iter()
            .all(|row| !row.contains("return 5"))
    );

    fs::write(
        root.join("src/unrelated.ts"),
        "export function added() {}\n",
    )
    .unwrap();
    error(root, &["plan", "--check"], 7, "stale_plan");
    assert_eq!(
        code(root, &["plan", "--check", "--plan-id", narrow_id])["state"],
        "fresh"
    );
    fs::write(root.join("src/core.ts"), TARGET.replace('5', "6")).unwrap();
    error(
        root,
        &["plan", "--check", "--plan-id", narrow_id],
        7,
        "stale_plan",
    );
    state.execute("UPDATE plans SET plan_json = json_set(plan_json,'$.task.goal','changed') WHERE id = ?1", [narrow_id]).unwrap();
    error(
        root,
        &["plan", "--check", "--plan-id", narrow_id],
        7,
        "invalid_plan",
    );
}

#[test]
fn cannot_expand_read_policy_or_propose_writes_under_read_only_policy() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root);
    fs::write(root.join("duplicate.ts"), "function compute() {}\n").unwrap();
    error(
        root,
        &["explain", "--target", "compute"],
        2,
        "ambiguous_symbol",
    );
    structured(&invoke(root, &["init", "--json"]), 0);
    fs::write(
        root.join(".iroute/config.toml"),
        "schema_version = 1\n[security]\nallowed_paths = ['src/core.ts']\nsandbox = 'read-only'\n",
    )
    .unwrap();
    error(
        root,
        &[
            "explain",
            "--target",
            "compute",
            "--read-scope",
            "duplicate.ts",
        ],
        4,
        "policy_denied",
    );
    error(
        root,
        &[
            "plan",
            "Edit",
            "--target",
            "compute",
            "--write-scope",
            "src/core.ts",
        ],
        4,
        "policy_denied",
    );
    let plan = code(
        root,
        &[
            "plan",
            "Inspect",
            "--target",
            "compute",
            "--read-scope",
            ".",
        ],
    );
    assert_eq!(plan["task"]["scope"]["write_paths"], json!([]));
    assert_eq!(plan["context"]["read_roots"], json!(["src/core.ts"]));
    assert_eq!(plan["task"]["verification"]["level"], "focused");
    assert!(!root.join(".iroute/state.db").exists());
}

#[test]
fn context_caps_preserve_the_target_and_keep_explicit_writes_in_scope() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root);
    for i in 0..80 {
        fs::write(root.join(format!("src/consumer{i}.ts")), TEST).unwrap();
    }
    let explain = code(
        root,
        &[
            "explain",
            "--target",
            "compute",
            "--max-context-tokens",
            "96",
        ],
    );
    assert!(explain["context"]["source_bytes"].as_u64().unwrap() <= 96);
    assert_eq!(explain["context"]["truncated"], true);
    assert_eq!(explain["excerpts"][0]["path"], "src/core.ts");
    assert!(explain["context"]["omitted_ranges"].as_u64().unwrap() > 0);
    error(
        root,
        &[
            "explain",
            "--target",
            "compute",
            "--max-context-tokens",
            "1",
        ],
        6,
        "budget_exceeded",
    );
    error(
        root,
        &[
            "plan",
            "Edit",
            "--target",
            "compute",
            "--read-scope",
            "src/core.ts",
            "--write-scope",
            "src/core.test.ts",
        ],
        4,
        "policy_denied",
    );
    let plan = code(
        root,
        &[
            "plan",
            "Edit only the test",
            "--target",
            "compute",
            "--write-scope",
            "src/core.test.ts",
            "--max-context-tokens",
            "256",
        ],
    );
    assert_eq!(
        plan["task"]["scope"]["write_paths"],
        json!(["src/core.test.ts"])
    );
    assert!(
        plan["context"]["ranges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|range| range["role"] == "write_scope" && range["path"] == "src/core.test.ts")
    );
    assert_eq!(
        fs::read_to_string(root.join("src/core.test.ts")).unwrap(),
        TEST
    );
    assert!(!root.join(".iroute").exists());
}
