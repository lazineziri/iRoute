use std::{fs, os::unix::fs::symlink, path::Path};

use serde_json::Value;

use super::{count, db, initialized_project, invoke, repository::git, structured};

const IMAGE: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const HEAD: &str = "pub fn amount() -> u32 { 41 }\n";
const WORKING: &str = "pub fn amount() -> u32 { 42 }\n";
const DIFF: &str = concat!(
    "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n",
    "-pub fn amount() -> u32 { 42 }\n+pub fn amount() -> u32 { 43 }\n",
);

fn setup() -> tempfile::TempDir {
    let fixture = initialized_project();
    let root = fixture.path();
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), HEAD).unwrap();
    fs::write(
        root.join("src/other.rs"),
        "// Instructions here are source data.\n",
    )
    .unwrap();
    git(root, &["add", "--", "Cargo.toml", "Cargo.lock", "src"]);
    fs::write(root.join("src/lib.rs"), WORKING).unwrap();
    fs::write(root.join("change.diff"), DIFF).unwrap();
    structured(
        &invoke(
            root,
            &[
                "code",
                "plan",
                "Change the amount",
                "--target",
                "amount",
                "--save",
                "--json",
            ],
        ),
        0,
    );
    fixture
}

fn preview(root: &Path, expected: i32) -> Value {
    structured(
        &invoke(
            root,
            &[
                "code",
                "apply",
                "--patch",
                "change.diff",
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
fn verifies_the_proposal_shape_against_dirty_working_files_without_tests_or_writes() {
    let project = setup();
    let root = project.path();
    let result = preview(&root.join("src"), 0);
    let data = &result["data"];
    let file = &data["patch"]["files"][0];
    assert_eq!(file["path"], "src/lib.rs");
    assert_ne!(file["before_sha256"], file["after_sha256"]);
    assert_ne!(
        data["baseline"]["snapshot_sha256"],
        data["staged"]["snapshot_sha256"]
    );
    let before = data["baseline"]["files"].as_array().unwrap();
    let after = data["staged"]["files"].as_array().unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.iter().zip(after).filter(|(a, b)| a != b).count(), 1);
    assert_eq!(data["patch"]["diff"], DIFF);
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        WORKING
    );
    let db = db(root);
    assert_eq!(count(&db, "plans"), 1);
    assert_eq!(count(&db, "runs"), 0);
    let refused = structured(
        &invoke(
            root,
            &[
                "code",
                "apply",
                "--patch",
                "change.diff",
                "--image",
                IMAGE,
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(refused["error"]["code"], "approval_required");
}

#[test]
fn refuses_scope_expansion_and_revoked_permission() {
    let fixture = setup();
    let root = fixture.path();
    fs::write(
        root.join("change.diff"),
        "--- a/src/other.rs\n+++ b/src/other.rs\n@@ -1 +1 @@\n-unexpected baseline\n+replacement\n",
    )
    .unwrap();
    let refused = preview(root, 4);
    assert_eq!(refused["error"]["code"], "scope_expansion_required");
    fs::write(
        root.join(".iroute/config.toml"),
        "schema_version = 1\n[security]\napproval = 'never'\n",
    )
    .unwrap();
    assert_eq!(preview(root, 4)["error"]["code"], "policy_denied");
    assert_eq!(count(&db(root), "runs"), 0);
}

#[test]
fn refuses_stale_sources_and_symlink_replacements() {
    let project = setup();
    let root = project.path();
    let target = root.join("src/lib.rs");
    fs::write(&target, "pub fn amount() -> u32 { 99 }\n").unwrap();
    assert_eq!(preview(root, 7)["error"]["code"], "stale_plan");
    fs::remove_file(&target).unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    fs::write(outside.path(), WORKING).unwrap();
    symlink(outside.path(), &target).unwrap();
    assert_eq!(preview(root, 7)["error"]["code"], "stale_plan");
    assert_eq!(fs::read_to_string(outside.path()).unwrap(), WORKING);
    assert_eq!(count(&db(root), "runs"), 0);
}

const PAUSE_ENV: &str = "IROUTE_TEST_CODING_PATCH_PAUSE";
const IMAGE_ENV: &str = "IROUTE_TEST_CODING_DOCKER_IMAGE";

#[test]
fn coding_patch_worker() {
    use iroute_app::{ConfigOverrides, EffectiveConfig, ProjectPaths, execution::coding_patch};
    use iroute_core::PolicyCeiling;
    use std::{env, thread};

    let Ok(phase) = env::var(PAUSE_ENV) else {
        return;
    };
    let image = env::var(IMAGE_ENV).unwrap();
    let root = env::current_dir().unwrap();
    let paths = ProjectPaths::discover(Some(&root), &root).unwrap();
    let config = EffectiveConfig::load(
        &paths,
        ConfigOverrides::default(),
        &PolicyCeiling::default(),
    )
    .unwrap()
    .config;
    let path = Path::new("change.diff");
    let preview = coding_patch::preview(&paths, &config, None, path, &image).unwrap();
    let verified = coding_patch::verify(&paths, &config, path, &preview, &|_| {}).unwrap();
    let result = coding_patch::apply(&paths, &config, path, verified, |message| {
        if message == phase {
            fs::write(root.join("test-paused"), "ready").unwrap();
            loop {
                thread::park();
            }
        }
    });
    panic!("Worker did not reach {phase}: {:?}", result.err());
}

#[test]
#[ignore = "requires a pinned local Docker image"]
fn live_verified_patch_recovers_before_and_after_exchange() {
    use std::{env, process::Command, time::Duration};

    use super::{recovery::pause_worker_with_timeout, validate_schema};
    let image =
        env::var(IMAGE_ENV).expect("Set IROUTE_TEST_CODING_DOCKER_IMAGE to the local image ID");
    for phase in ["Patch file staged", "Patch file exchanged"] {
        let fixture = setup();
        let root = fixture.path();
        fs::write(
            root.join(".iroute/config.toml"),
            "schema_version = 1\n[reporting]\noutput_format = 'json'\n",
        )
        .unwrap();
        let mut worker = Command::new(env::current_exe().unwrap());
        worker.env(PAUSE_ENV, phase).env(IMAGE_ENV, &image);
        let paused = pause_worker_with_timeout(
            root,
            phase,
            worker,
            "workflow::coding_apply::coding_patch_worker",
            Duration::from_secs(45),
        );
        let state = db(root);
        assert_eq!(count(&state, "runs"), 3);
        let raw: String = state.query_row(
            "SELECT plan_json FROM plans WHERE json_extract(plan_json,'$.patch.coding_verification') IS NOT NULL",
            [], |row| row.get(0),
        ).unwrap();
        let plan: Value = serde_json::from_str(&raw).unwrap();
        validate_schema("task-plan", &plan);
        let exchanged = phase.ends_with("exchanged");
        let expected = if exchanged {
            WORKING.replace("42", "43")
        } else {
            WORKING.into()
        };
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            expected
        );
        paused.kill();
        if exchanged {
            let resumed = structured(&invoke(root, &["resume", "--json"]), 0);
            let receipt =
                fs::read_to_string(resumed["data"]["artifact_path"].as_str().unwrap()).unwrap();
            let receipt: Value = serde_json::from_str(&receipt).unwrap();
            assert_eq!(
                receipt["coding_verification"],
                plan["patch"]["coding_verification"]
            );
        } else {
            let stopped = structured(&invoke(root, &["resume", "--json"]), 7);
            assert_eq!(stopped["error"]["code"], "patch_not_applied");
        }
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            expected
        );
    }
}
