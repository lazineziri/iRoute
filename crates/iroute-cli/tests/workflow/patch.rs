use std::fs;

use serde_json::{Value, json};

use super::{count, db, initialized_project, invoke, structured, validate_schema};

const BASELINE: &str = "one\ntwo\nthree\nfour\nfive\n";
const DIFF: &str = concat!(
    "diff --git a/src/notes.txt b/src/notes.txt\n",
    "index 7a60df3..6258100 100644\n",
    "--- a/src/notes.txt\n+++ b/src/notes.txt\n",
    "@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n",
    "@@ -5 +5 @@\n-five\n+FIVE\n",
    "--- a/src/empty.txt\n+++ b/src/empty.txt\n",
    "@@ -0,0 +1 @@\n+pub const NAME: &str = \"iRoute\";\n",
);

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod application {
    use std::{env, os::unix::fs::PermissionsExt, path::Path, process::Command, thread};

    use iroute_app::{ConfigOverrides, EffectiveConfig, ProjectPaths, execution};
    use iroute_core::PolicyCeiling;

    use super::*;
    use crate::workflow::recovery::{PausedChild, pause_worker};

    const PAUSE_ENV: &str = "IROUTE_TEST_PATCH_PAUSE";

    fn plan(root: &Path) {
        fs::create_dir(root.join("src")).unwrap();
        let target = root.join("src/notes.txt");
        fs::write(&target, "old\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o740)).unwrap();
        fs::write(
            root.join("proposed.diff"),
            "--- a/src/notes.txt\n+++ b/src/notes.txt\n@@ -1 +1 @@\n-old\n+new\n",
        )
        .unwrap();
        structured(
            &invoke(
                root,
                &["plan", "Update notes", "--patch", "proposed.diff", "--json"],
            ),
            0,
        );
    }

    #[test]
    fn patch_worker() {
        let Ok(phase) = env::var(PAUSE_ENV) else {
            return;
        };
        let root = env::current_dir().unwrap();
        let paths = ProjectPaths::discover(Some(&root), &root).unwrap();
        let effective = EffectiveConfig::load(
            &paths,
            ConfigOverrides::default(),
            &PolicyCeiling::default(),
        )
        .unwrap();
        let preview = execution::prepare_patch(&paths, &effective.config, None, None).unwrap();
        let result = execution::apply_patch(&paths, &effective.config, &preview, None, |message| {
            if message == phase {
                fs::write(root.join("test-paused"), b"ready").unwrap();
                loop {
                    thread::park();
                }
            }
        });
        panic!("Worker did not reach {phase}: {:?}", result.err());
    }

    fn pause_apply(root: &Path, phase: &str) -> PausedChild {
        let mut command = Command::new(env::current_exe().unwrap());
        command.env(PAUSE_ENV, phase);
        pause_worker(
            root,
            phase,
            command,
            "workflow::patch::application::patch_worker",
        )
    }

    fn run_id(root: &Path) -> String {
        db(root)
            .query_row("SELECT id FROM runs", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn resumes_after_exchange_and_commits_a_verified_receipt() {
        let project = initialized_project();
        let root = project.path();
        let target = root.join("src/notes.txt");
        plan(root);
        let worker = pause_apply(root, "Patch file exchanged");
        let run_id = run_id(root);
        let backup = root.join(format!("src/.iroute-patch-{run_id}"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "new\n");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old\n");
        let active = structured(&invoke(root, &["resume", "--json"]), 7);
        assert_eq!(active["error"]["code"], "run_active");
        worker.kill();

        fs::write(
            root.join("followup.diff"),
            "--- a/src/notes.txt\n+++ b/src/notes.txt\n@@ -1 +1 @@\n-new\n+later\n",
        )
        .unwrap();
        structured(
            &invoke(
                root,
                &["plan", "Follow-up", "--patch", "followup.diff", "--json"],
            ),
            0,
        );
        let paths = ProjectPaths::new(root.canonicalize().unwrap(), None);
        let config = EffectiveConfig::load(
            &paths,
            ConfigOverrides::default(),
            &PolicyCeiling::default(),
        )
        .unwrap()
        .config;
        let preview = execution::prepare_patch(&paths, &config, None, None).unwrap();
        let conflict = execution::apply_patch(&paths, &config, &preview, None, |_| {})
            .err()
            .unwrap();
        assert_eq!(conflict.code, "patch_run_exists");
        assert_eq!(conflict.run_id.as_deref(), Some(run_id.as_str()));
        assert_eq!(count(&db(root), "runs"), 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "new\n");

        let resumed = structured(&invoke(&root.join("src"), &["resume", "--json"]), 0);
        validate_schema("task-result", &resumed["data"]["result"]);
        assert_eq!(resumed["data"]["result"]["task_id"], "apply-patch");
        assert_eq!(resumed["data"]["result"]["run_id"], run_id);
        assert_eq!(resumed["data"]["result"]["usage"]["input_tokens"], 0);
        assert!(
            fs::read_to_string(resumed["data"]["artifact_path"].as_str().unwrap())
                .unwrap()
                .contains("# Patch applied")
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "new\n");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o740
        );
        assert!(!backup.exists());
        assert_eq!(count(&db(root), "artifacts"), 1);
        let step: (String, String, String) = db(root).query_row(
            "SELECT approval, state, result_digest FROM step_intents WHERE step_id = 'apply-patch'", [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(
            (step.0.as_str(), step.1.as_str(), step.2.len()),
            ("interactive", "applied", 64)
        );
        fs::write(target, "a later change\n").unwrap();
        assert_eq!(
            structured(&invoke(root, &["resume", &run_id, "--json"]), 0),
            resumed
        );
    }

    #[test]
    fn interrupted_staging_is_never_replayed_without_approval() {
        let project = initialized_project();
        let root = project.path();
        plan(root);
        pause_apply(root, "Patch file staged").kill();
        let staged = root.join(format!("src/.iroute-patch-{}", run_id(root)));
        assert_eq!(fs::read_to_string(&staged).unwrap(), "new\n");
        let resume = structured(&invoke(root, &["resume", "--json"]), 7);
        assert_eq!(resume["error"]["code"], "patch_not_applied");
        assert_eq!(
            fs::read_to_string(root.join("src/notes.txt")).unwrap(),
            "old\n"
        );
        assert!(!staged.exists());
        assert_eq!(count(&db(root), "artifacts"), 0);
        assert_eq!(
            structured(&invoke(root, &["resume", "--json"]), 7)["error"]["code"],
            "no_interrupted_runs"
        );
    }

    #[test]
    fn recovery_preserves_conflicting_files() {
        let project = initialized_project();
        let root = project.path();
        plan(root);
        pause_apply(root, "Patch file exchanged").kill();
        let target = root.join("src/notes.txt");
        let backup = root.join(format!("src/.iroute-patch-{}", run_id(root)));
        fs::write(&target, "another editor changed this\n").unwrap();
        let result = structured(&invoke(root, &["resume", "--json"]), 7);
        assert_eq!(result["error"]["code"], "effect_conflict");
        assert_eq!(
            fs::read_to_string(target).unwrap(),
            "another editor changed this\n"
        );
        assert_eq!(fs::read_to_string(backup).unwrap(), "old\n");
        assert_eq!(count(&db(root), "artifacts"), 0);
    }
}

#[test]
fn patch_preview_uses_project_and_saved_diff_without_editing_files() {
    let project = initialized_project();
    let root = project.path();
    let source = root.join("src");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("notes.txt"), BASELINE).unwrap();
    fs::write(source.join("empty.txt"), "").unwrap();
    fs::write(root.join("proposed.diff"), DIFF).unwrap();

    let plan = structured(
        &invoke(
            &source,
            &[
                "plan",
                "Update notes",
                "--patch",
                "proposed.diff",
                "--output",
                "plan.json",
                "--json",
            ],
        ),
        0,
    )["data"]
        .clone();
    validate_schema("task-plan", &plan);
    assert_eq!(plan["tasks"][0]["requires_approval"], true);
    assert_eq!(plan["tasks"][1]["dependencies"], json!(["apply-patch"]));
    assert_eq!(
        plan["patch"]["files"][0],
        json!({
            "path": "src/notes.txt",
            "before_sha256": "bd730ce8302e79285f8badd523321160eee75d1023990d6a4f9f703cae7ef184",
            "after_sha256": "753c2def2963b8e54c6cc3f3dcf80b62ad507ea00a07fc361aea686d553fa53c",
        })
    );
    assert_eq!(
        plan["patch"]["files"][1]["after_sha256"],
        "647ab78520c60b2303bc2cb84742b1608e95b460dff5e80fdbaf49239ab52f57"
    );
    let exported: Value =
        serde_json::from_slice(&fs::read(root.join("plan.json")).unwrap()).unwrap();
    assert_eq!(exported, plan);

    fs::write(root.join("proposed.diff"), "Changed proposal on disk\n").unwrap();
    structured(
        &invoke(root, &["plan", "A newer ordinary plan", "--json"]),
        0,
    );
    let preview = structured(&invoke(&source, &["apply", "--preview", "--json"]), 0);
    let plan_id = plan["id"].as_str().unwrap();
    assert_eq!(preview["data"]["plan_id"], plan_id);
    assert_eq!(preview["data"]["source_digest"], plan["source_digest"]);
    assert_eq!(preview["data"]["diff"], DIFF);
    assert_eq!(preview["data"]["requires_approval"], true);
    assert_eq!(
        preview,
        structured(&invoke(root, &["apply", plan_id, "--preview", "--json"]), 0)
    );
    assert_eq!(
        structured(&invoke(root, &["apply", plan_id, "--json"]), 4)["error"]["code"],
        "approval_required"
    );
    assert_eq!(
        fs::read_to_string(source.join("notes.txt")).unwrap(),
        BASELINE
    );
    assert!(fs::read(source.join("empty.txt")).unwrap().is_empty());
    let journal = db(root);
    assert_eq!(count(&journal, "plans"), 2);
    assert_eq!(count(&journal, "runs"), 0);
    assert_eq!(count(&journal, "step_intents"), 0);

    fs::write(
        source.join("notes.txt"),
        BASELINE.replace("three", "different"),
    )
    .unwrap();
    let stale = structured(&invoke(&source, &["apply", "--preview", "--json"]), 4);
    assert_eq!(stale["error"]["code"], "stale_source");
    assert_eq!(count(&journal, "plans"), 2);
}

#[test]
fn patch_preview_rejects_tampered_manifest_and_missing_plan() {
    let project = initialized_project();
    let root = project.path();
    let empty = structured(&invoke(root, &["apply", "--preview", "--json"]), 2);
    assert_eq!(empty["error"]["code"], "patch_plan_not_found");
    assert!(!root.join(".iroute/state.db").exists());

    fs::write(root.join("notes.txt"), "old\n").unwrap();
    fs::write(
        root.join("proposed.diff"),
        "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-old\n+new\n",
    )
    .unwrap();
    let plan = structured(
        &invoke(
            root,
            &["plan", "Update notes", "--patch", "proposed.diff", "--json"],
        ),
        0,
    );
    let journal = db(root);
    journal.execute("UPDATE plans SET plan_json = json_set(plan_json, '$.patch.files[0].after_sha256', 'tampered')", []).unwrap();
    let rejected = structured(
        &invoke(
            root,
            &[
                "apply",
                plan["data"]["id"].as_str().unwrap(),
                "--preview",
                "--json",
            ],
        ),
        7,
    );
    assert_eq!(rejected["error"]["code"], "invalid_patch_plan");
    assert_eq!(fs::read_to_string(root.join("notes.txt")).unwrap(), "old\n");
}

#[test]
fn patch_plan_rejects_unsafe_targets_and_invalid_hunks_before_saving() {
    let project = initialized_project();
    let root = project.path();
    fs::write(root.join("notes.txt"), "old\n").unwrap();
    fs::write(root.join(".env"), "old\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("notes.txt"), root.join("alias.txt")).unwrap();
    for (diff, exit, code) in [
        (
            "--- a/../escape\n+++ b/../escape\n@@ -1 +1 @@\n-old\n+new\n",
            4,
            "policy_denied",
        ),
        (
            "--- a/.env\n+++ b/.env\n@@ -1 +1 @@\n-old\n+new\n",
            4,
            "policy_denied",
        ),
        (
            "--- a/notes.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n",
            2,
            "invalid_patch",
        ),
        (
            "--- a/notes.txt\n+++ b/moved.txt\n@@ -1 +1 @@\n-old\n+new\n",
            2,
            "invalid_patch",
        ),
        (
            "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1 @@\n-wrong\n+new\n",
            4,
            "patch_mismatch",
        ),
        (
            "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1,2 @@\n-old\n+new\n",
            2,
            "invalid_patch",
        ),
        #[cfg(unix)]
        (
            "--- a/alias.txt\n+++ b/alias.txt\n@@ -1 +1 @@\n-old\n+new\n",
            4,
            "policy_denied",
        ),
    ] {
        fs::write(root.join("proposed.diff"), diff).unwrap();
        let result = structured(
            &invoke(
                root,
                &[
                    "plan",
                    "Test invalid patch",
                    "--patch",
                    "proposed.diff",
                    "--json",
                ],
            ),
            exit,
        );
        assert_eq!(result["error"]["code"], code, "{diff}");
        assert!(!root.join(".iroute/state.db").exists());
    }
}
