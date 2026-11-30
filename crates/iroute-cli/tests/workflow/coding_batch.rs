use std::{fs, path::Path};

use serde_json::{Value, json};

use super::{count, db, initialized_project, invoke, repository::git, structured};

const IMAGE: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const IMAGE_ENV: &str = "IROUTE_TEST_CODING_DOCKER_IMAGE";
const ACTION_ENV: &str = "IROUTE_TEST_CODING_BATCH_ACTION";
const SOURCE: &str = "pub fn value() -> u32 { 1 }\n";

fn fixture(right: u32) -> tempfile::TempDir {
    fixture_with_delay(right, 300)
}

fn fixture_with_delay(right: u32, worker_delay_ms: u64) -> tempfile::TempDir {
    let fixture = initialized_project();
    let root = fixture.path();
    git(root, &["init", "-q"]);
    fs::create_dir(root.join("src")).unwrap();
    let test_source = format!(
        "pub mod left;\npub mod right;\n\
         #[test] fn pair() {{\n\
         let total = left::value() + right::value();\n\
         if left::value() != 1 || right::value() != 1 {{\n\
         std::thread::sleep(std::time::Duration::from_millis({worker_delay_ms}));\n\
         }}\nassert!(total <= 3);\n}}\n"
    );
    for (path, text) in [
        (
            "Cargo.toml",
            "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "Cargo.lock",
            "version = 4\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n",
        ),
        ("src/lib.rs", &test_source),
        ("src/left.rs", "pub fn value() -> u32 { 0 }\n"),
        ("src/right.rs", SOURCE),
        ("notes.txt", "Saved notes\n"),
    ] {
        fs::write(root.join(path), text).unwrap();
    }
    git(
        root,
        &["add", "Cargo.toml", "Cargo.lock", "src", "notes.txt"],
    );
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
    fs::write(root.join("src/left.rs"), SOURCE).unwrap();
    fs::write(root.join("notes.txt"), "Local draft\n").unwrap();
    for (name, after) in [("left", 2), ("right", right)] {
        let target = format!("src/{name}.rs");
        fs::write(root.join(format!("{name}.diff")), format!(
            "--- a/{target}\n+++ b/{target}\n@@ -1 +1 @@\n-{SOURCE}+pub fn value() -> u32 {{ {after} }}\n"
        )).unwrap();
        structured(
            &invoke(
                root,
                &[
                    "code",
                    "plan",
                    "Change a value",
                    "--target",
                    &target,
                    "--save",
                    "--json",
                ],
            ),
            0,
        );
    }
    manifest(root, "src/right.rs", &[], &[]);
    fixture
}

fn manifest(root: &Path, right: &str, left_dependencies: &[&str], right_dependencies: &[&str]) {
    fs::write(root.join("batch.json"), json!({"tasks": [
        {"id": "right", "target": right, "patch": "right.diff", "depends_on": right_dependencies},
        {"id": "left", "target": "src/left.rs", "patch": "left.diff", "depends_on": left_dependencies}
    ]}).to_string()).unwrap();
}

fn preview(root: &Path, expected: i32) -> Value {
    structured(
        &invoke(
            root,
            &[
                "code",
                "batch",
                "--manifest",
                "batch.json",
                "--image",
                IMAGE,
                "--preview",
                "--json",
            ],
        ),
        expected,
    )
}

fn status(root: &Path) -> Value {
    structured(&invoke(root, &["code", "batch-status", "--json"]), 0)["data"].clone()
}

fn assert_primary_unchanged(root: &Path) {
    assert_eq!(
        fs::read_to_string(root.join("src/left.rs")).unwrap(),
        SOURCE
    );
    assert_eq!(
        fs::read_to_string(root.join("src/right.rs")).unwrap(),
        SOURCE
    );
    assert_eq!(
        fs::read_to_string(root.join("notes.txt")).unwrap(),
        "Local draft\n"
    );
    assert!(!root.join(".git/worktrees").exists());
}

#[test]
fn coding_batch_selects_plans_by_path_and_limits_dependent_workers() {
    let project = fixture(0);
    let root = project.path();
    let independent = preview(&root.join("src"), 0);
    let independent = &independent["data"];
    assert_eq!(independent["max_parallel"], 2);
    assert_eq!(independent["workers"][0]["id"], "left");
    assert_eq!(independent["workers"][1]["id"], "right");
    assert_ne!(
        independent["workers"][0]["plan_id"],
        independent["workers"][1]["plan_id"]
    );
    manifest(root, "src/right.rs", &[], &["left"]);
    let dependent = preview(root, 0);
    assert_ne!(
        independent["approval_sha256"],
        dependent["data"]["approval_sha256"]
    );
    assert_eq!(
        dependent["data"]["workers"][1]["check"]["files"],
        dependent["data"]["integrated"]["files"]
    );
    assert_ne!(
        independent["workers"][1]["check"]["files"],
        dependent["data"]["workers"][1]["check"]["files"]
    );
    assert_eq!(count(&db(root), "runs"), 0);
    assert_primary_unchanged(root);
}

#[test]
fn coding_batch_refuses_overlapping_paths_cycles_and_base_drift() {
    let project = fixture(0);
    let root = project.path();
    manifest(root, "src/left.rs", &[], &[]);
    assert_eq!(preview(root, 4)["error"]["code"], "batch_write_conflict");
    manifest(root, "src/right.rs", &["right"], &["left"]);
    assert_eq!(
        preview(root, 2)["error"]["code"],
        "invalid_batch_dependencies"
    );
    manifest(root, "src/right.rs", &[], &["unknown"]);
    assert_eq!(
        preview(root, 2)["error"]["code"],
        "invalid_batch_dependencies"
    );
    manifest(root, "src/right.rs", &[], &[]);
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "Moved HEAD",
        ],
    );
    assert_eq!(preview(root, 7)["error"]["code"], "stale_plan");
    assert_eq!(count(&db(root), "runs"), 0);
    assert_primary_unchanged(root);
}

#[test]
fn coding_batch_worker() {
    use iroute_app::{ConfigOverrides, EffectiveConfig, ProjectPaths, execution::coding_batch};
    use iroute_core::PolicyCeiling;
    use std::{env, thread};

    let Ok(action) = env::var(ACTION_ENV) else {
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
    let manifest = Path::new("batch.json");
    let preview = coding_batch::preview(&paths, &config, manifest, &image).unwrap();
    let progress = |message: &str| {
        if message == action {
            fs::write(root.join("test-paused"), "ready").unwrap();
            loop {
                thread::park();
            }
        }
    };
    let checked = coding_batch::verify(&paths, &config, manifest, &preview, &progress);
    if action.ends_with("_failed") {
        assert_eq!(checked.err().unwrap().code, action);
        return;
    }
    let verified = checked.unwrap();
    coding_batch::export(&paths, &config, manifest, verified, progress).unwrap();
}

#[test]
#[ignore = "requires a pinned local Docker image"]
fn live_coding_batch_checks_integration_and_recovers_publication() {
    use super::recovery::pause_worker_with_timeout;
    use std::{env, process::Command, time::Duration};

    let image =
        env::var(IMAGE_ENV).expect("Set IROUTE_TEST_CODING_DOCKER_IMAGE to the local image ID");
    let worker = |action: &str| {
        let mut command = Command::new(env::current_exe().unwrap());
        command.env(ACTION_ENV, action).env(IMAGE_ENV, &image);
        command
    };
    const TEST: &str = "workflow::coding_batch::coding_batch_worker";
    for (phase, published) in [
        ("Batch export intent recorded", false),
        ("Batch diff published", true),
    ] {
        let project = fixture(0);
        let root = project.path();
        let paused =
            pause_worker_with_timeout(root, phase, worker(phase), TEST, Duration::from_secs(60));
        assert_primary_unchanged(root);
        let active = status(root);
        assert_eq!(active["status"], "publishing");
        assert_eq!(active["active"], true);
        paused.kill();
        let saved = status(root);
        assert_eq!(
            saved["status"],
            if published { "exported" } else { "interrupted" }
        );
        assert_eq!(saved["active"], false);
        let completed = saved["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event"] == "check_finished")
            .collect::<Vec<_>>();
        assert_eq!(completed.len(), 4);
        assert_eq!(completed[0]["phase"], "baseline");
        assert_eq!(completed[3]["phase"], "integration");
        assert!(completed.iter().all(|event| event["exit_code"] == 0));
        let started = saved["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["phase"] == "worker" && event["event"] == "check_started")
            .count();
        assert_eq!(started, 2);
        assert_eq!(count(&db(root), "runs"), 4);
        if let Some(path) = saved["export_path"].as_str() {
            let diff = fs::read_to_string(root.join(path)).unwrap();
            assert_eq!(diff, saved["approval"]["combined_diff"].as_str().unwrap());
            git(root, &["apply", "--check", path]);
            fs::write(root.join(path), "Altered after publication").unwrap();
            let changed = structured(&invoke(root, &["code", "batch-status", "--json"]), 7);
            assert_eq!(changed["error"]["code"], "batch_export_conflict");
        } else {
            assert!(!published);
        }
        assert_primary_unchanged(root);
    }

    for (right, code, runs) in [
        (2, "batch_integration_failed", 4),
        (3, "batch_worker_failed", 3),
    ] {
        let project = fixture(right);
        let root = project.path();
        let output = worker(code)
            .current_dir(root)
            .env("HOME", root.join("test-home"))
            .env("XDG_CONFIG_HOME", root.join("test-user-config"))
            .args(["--exact", TEST, "--nocapture"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let failed = status(root);
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error_code"], code);
        assert!(failed["export_path"].is_null());
        assert_eq!(count(&db(root), "runs"), runs);
        let checks = failed["events"].as_array().unwrap();
        let regression = checks
            .iter()
            .find(|event| event["exit_code"] == 101)
            .unwrap();
        assert_eq!(
            regression["phase"],
            if runs == 4 { "integration" } else { "worker" }
        );
        assert_primary_unchanged(root);
    }
}

#[test]
#[ignore = "requires a pinned local Docker image"]
fn live_coding_batch_cancels_active_workers() {
    use iroute_app::{ConfigOverrides, EffectiveConfig, ProjectPaths, execution::coding_batch};
    use iroute_core::PolicyCeiling;
    use std::{
        env,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    let image =
        env::var(IMAGE_ENV).expect("Set IROUTE_TEST_CODING_DOCKER_IMAGE to the local image ID");
    let project = fixture_with_delay(0, 20_000);
    let root = project.path().canonicalize().unwrap();
    let paths = ProjectPaths::new(root.clone(), None);
    let config = EffectiveConfig::load(
        &paths,
        ConfigOverrides::default(),
        &PolicyCeiling::default(),
    )
    .unwrap()
    .config;
    let manifest = Path::new("batch.json");
    let preview = coding_batch::preview(&paths, &config, manifest, &image).unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            coding_batch::verify(&paths, &config, manifest, &preview, &|message| {
                if message.starts_with("Checking worker ") {
                    sender.send(()).unwrap();
                }
            })
        });
        receiver.recv_timeout(Duration::from_secs(30)).unwrap();
        receiver.recv_timeout(Duration::from_secs(30)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let running = status(&root);
            let running_workers = running["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["phase"] == "worker" && event["event"] == "check_started")
                .count();
            if running_workers == 2 {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(500));
        let cancelled = structured(
            &invoke(&root, &["code", "batch-status", "--cancel", "--json"]),
            0,
        );
        assert_eq!(cancelled["data"]["status"], "cancelling");
        assert_eq!(
            worker.join().unwrap().err().unwrap().code,
            "batch_cancelled"
        );
    });
    let done = status(&root);
    assert_eq!(done["status"], "cancelled");
    assert!(done["export_path"].is_null());
    assert_eq!(count(&db(&root), "runs"), 3);
    assert_primary_unchanged(&root);
}
