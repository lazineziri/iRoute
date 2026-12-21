use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{count, db, initialized_project, invoke, repository::git, structured};

const IMAGE: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const SOURCE: &str = include_str!("../../src/terminal_confirmation.rs");
const TARGET: &str = "src/terminal_confirmation.rs";
const OLD: &str = "    Ok(answer.trim() == token)";
const FIX: &str = r#"    Ok(answer.trim_end_matches(['\r', '\n']) == token)"#;
const OTHER_FIX: &str = r#"    Ok(answer.strip_suffix("\r\n").or_else(|| answer.strip_suffix('\n')).unwrap_or(&answer) == token)"#;

fn setup() -> tempfile::TempDir {
    let project = initialized_project();
    let root = project.path();
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("eval")).unwrap();
    for (path, text) in [
        (
            "Cargo.toml",
            "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n",
        ),
        (TARGET, SOURCE),
        (
            "src/lib.rs",
            concat!(
                "pub mod terminal_confirmation;\n",
                "#[derive(Debug)] pub struct Failure;\n",
                "impl Failure { fn new(_: u8, _: &str, _: &str) -> Self { Self } }\n",
                "#[test] fn accepts_exact() {\n",
                "    let accepted = terminal_confirmation::prompt(\"\", \"\", \"yes\", ",
                "&mut &b\"yes\\n\"[..], &mut Vec::new()).unwrap();\n",
                "    assert!(accepted);\n}\n",
                "#[test] fn preexisting_failure() { panic!(\"Known fixture failure\"); }\n",
            ),
        ),
        (
            "eval/private.rs.txt",
            concat!(
                "#[test] fn rejects_surrounding_whitespace() {\n",
                "    let accepted = fixture::terminal_confirmation::prompt(\"\", \"\", \"yes\", ",
                "&mut &b\" yes \\n\"[..], &mut Vec::new()).unwrap();\n",
                "    assert!(!accepted);\n}\n",
            ),
        ),
    ] {
        fs::write(root.join(path), text).unwrap();
    }
    git(root, &["add", "Cargo.toml", "Cargo.lock", "src", "eval"]);
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "Base",
        ],
    );
    structured(
        &invoke(
            root,
            &[
                "code",
                "plan",
                "Reject padding around approval tokens",
                "--target",
                TARGET,
                "--save",
                "--json",
            ],
        ),
        0,
    );
    project
}

fn patch(root: &Path, name: &str, replacement: &str) -> usize {
    let line = SOURCE.lines().position(|line| line == OLD).unwrap() + 1;
    fs::write(
        root.join(format!("eval/{name}.diff")),
        format!("--- a/{TARGET}\n+++ b/{TARGET}\n@@ -{line} +{line} @@\n-{OLD}\n+{replacement}\n",),
    )
    .unwrap();
    line
}

fn suite(root: &Path, candidates: Value) {
    fs::write(
        root.join("eval/suite.json"),
        json!({
            "schema_version": 1,
            "cases": [{
                "id": "approval-token",
                "target": TARGET,
                "hidden_fixture": "eval/private.rs.txt",
                "hidden_tests": ["rejects_surrounding_whitespace"],
                "require_review": true,
                "candidates": candidates
            }]
        })
        .to_string(),
    )
    .unwrap();
}

fn preview(root: &Path, expected: i32) -> Value {
    structured(
        &invoke(
            root,
            &[
                "code",
                "evaluate",
                "--suite",
                "eval/suite.json",
                "--image",
                IMAGE,
                "--preview",
                "--json",
            ],
        ),
        expected,
    )
}

#[test]
fn coding_evaluation_previews_scope_hashes_and_rejects_unbound_evidence() {
    let project = setup();
    let root = project.path();
    patch(root, "direct", FIX);
    fs::write(root.join("eval/outside.diff"), "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-pub mod terminal_confirmation;\n+// removed\n").unwrap();
    suite(
        root,
        json!({
            "direct": {
                "patch": "eval/direct.diff",
                "observation": {"model_revision": "model-1", "conditions": "fixture", "base_snapshot_sha256": "different", "patch_sha256": "different"}
            },
            "routed": {"patch": "eval/outside.diff"}
        }),
    );
    let proposal = preview(&root.join("src"), 0);
    let case = &proposal["data"]["cases"][0];
    assert_eq!(
        case["candidates"]["direct"]["observation_error"],
        "unbound_observation"
    );
    assert_eq!(case["candidates"]["direct"]["review_required"], true);
    assert_eq!(
        case["candidates"]["routed"]["error"],
        "scope_expansion_required"
    );
    assert_ne!(case["baseline_sha256"], case["baseline_hidden_sha256"]);
    assert!(
        case["sources"]
            .as_array()
            .unwrap()
            .iter()
            .all(|file| { !file["path"].as_str().unwrap().starts_with("eval/") })
    );
    assert_eq!(count(&db(root), "runs"), 0);
    assert_eq!(fs::read_to_string(root.join(TARGET)).unwrap(), SOURCE);
    let unapproved = structured(
        &invoke(
            root,
            &[
                "code",
                "evaluate",
                "--suite",
                "eval/suite.json",
                "--image",
                IMAGE,
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(unapproved["error"]["code"], "approval_required");
}

#[test]
#[ignore = "requires a pinned local Docker image"]
fn live_coding_evaluation_grades_public_hidden_and_compiler_evidence() {
    use iroute_app::{
        ConfigOverrides, EffectiveConfig, ProjectPaths, execution::coding_evaluation,
    };
    use iroute_core::PolicyCeiling;

    let image = std::env::var("IROUTE_TEST_CODING_DOCKER_IMAGE").unwrap();
    let project = setup();
    let root = project.path().canonicalize().unwrap();
    let paths = ProjectPaths::new(root.clone(), None);
    let config = EffectiveConfig::load(
        &paths,
        ConfigOverrides::default(),
        &PolicyCeiling::default(),
    )
    .unwrap()
    .config;
    let file = Path::new("eval/suite.json");
    let line = patch(&root, "direct", FIX);
    patch(&root, "routed", "    Ok(answer == token)");
    patch(&root, "coding", OTHER_FIX);
    let mut candidates = json!({
        "direct": {"patch": "eval/direct.diff"},
        "routed": {"patch": "eval/routed.diff"},
        "coding_engine": {"patch": "eval/coding.diff"}
    });
    suite(&root, candidates.clone());
    let base = preview(&root, 0)["data"]["cases"][0].clone();
    for (arm, quote, elapsed) in [
        ("direct", FIX.trim(), 10),
        ("coding_engine", OTHER_FIX.trim(), 12),
    ] {
        let checksum = &base["candidates"][arm]["patch_sha256"];
        candidates[arm]["review"] = json!({
            "reviewer": "fixture reviewer",
            "patch_sha256": checksum,
            "approved": true,
            "findings": [{"line": line, "quote": quote, "detail": "The approval token comparison follows line input."}]
        });
        candidates[arm]["observation"] = json!({
            "model_revision": "fixture-model-revision",
            "conditions": "fixture conditions",
            "base_snapshot_sha256": base["baseline_sha256"],
            "patch_sha256": checksum,
            "elapsed_ms": elapsed
        });
    }
    suite(&root, candidates);
    let approval = coding_evaluation::preview(&paths, &config, file, &image).unwrap();
    let fixture_path = root.join("eval/private.rs.txt");
    let original_fixture = fs::read_to_string(&fixture_path).unwrap();
    fs::write(
        &fixture_path,
        format!("{original_fixture}\n// Changed after approval.\n"),
    )
    .unwrap();
    let rejected = coding_evaluation::run(&paths, &config, file, &approval, |_| {});
    assert_eq!(rejected.err().unwrap().code, "stale_evaluation");
    fs::write(fixture_path, original_fixture).unwrap();
    let result = coding_evaluation::run(&paths, &config, file, &approval, |_| {}).unwrap();
    let report: Value = serde_json::from_slice(&fs::read(&result.artifact_path).unwrap()).unwrap();
    let case = &report["results"][0];
    assert_eq!(case["baseline_public"]["exit_code"], 101);
    assert_eq!(
        case["baseline_hidden"]["failing_tests"][0],
        "rejects_surrounding_whitespace"
    );
    assert_eq!(case["candidates"]["direct"]["quality"], "verified");
    assert_eq!(
        case["candidates"]["direct"]["public_delta"]["existing_failures"][0],
        "preexisting_failure"
    );
    assert_eq!(
        case["candidates"]["routed"]["reason"],
        "new_public_regression"
    );
    assert_eq!(
        case["candidates"]["routed"]["public_delta"]["new_failures"][0],
        "accepts_exact"
    );
    assert_eq!(case["candidates"]["coding_engine"]["quality"], "verified");
    assert_eq!(
        case["comparisons_against_direct"]["coding_engine"]["elapsed_ms_delta"],
        2
    );
    assert!(case["comparisons_against_direct"]["coding_engine"]["cost_usd_delta"].is_null());

    patch(&root, "direct", "    Ok(does_not_exist == token)");
    patch(&root, "routed", "    Ok(answer.trim().to_owned() == token)");
    suite(
        &root,
        json!({
            "direct": {"patch": "eval/direct.diff"},
            "routed": {"patch": "eval/routed.diff"}
        }),
    );
    let approval = coding_evaluation::preview(&paths, &config, file, &image).unwrap();
    let result = coding_evaluation::run(&paths, &config, file, &approval, |_| {}).unwrap();
    let report: Value = serde_json::from_slice(&fs::read(result.artifact_path).unwrap()).unwrap();
    let candidates = &report["results"][0]["candidates"];
    assert_eq!(candidates["direct"]["reason"], "candidate_build_failed");
    assert_eq!(candidates["direct"]["public"]["compiler_codes"][0], "E0425");
    assert_eq!(candidates["routed"]["reason"], "hidden_test_failed");
    assert_eq!(candidates["coding_engine"]["quality"], "not_evaluated");
    assert_eq!(fs::read_to_string(root.join(TARGET)).unwrap(), SOURCE);
    assert!(!root.join("tests").exists());
}
