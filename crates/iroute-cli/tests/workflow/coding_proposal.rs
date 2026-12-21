use std::fs;

use serde_json::{Value, json};

use super::{
    Reply, SHOW_OK, configured_project, invoke, repository::git, serve, structured, success_stream,
};

const IMAGE: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const FUNCTION: &str = "pub fn amount() -> u32 {\n    42\n}\n";
const LIBRARY: &str = "pub mod secondary;\npub fn amount() -> u32 {\n    42\n}\n";
const SECONDARY: &str = "pub const MULTIPLIER: u32 = 2;\n";

fn repo(root: &std::path::Path) {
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
    fs::write(root.join("src/lib.rs"), LIBRARY.replace("42", "40")).unwrap();
    fs::write(root.join("src/secondary.rs"), SECONDARY).unwrap();
    fs::write(root.join("src/private.key"), "PRIVATE_FIXTURE_MARKER").unwrap();
    git(root, &["add", "--", "Cargo.toml", "Cargo.lock", "src"]);
    fs::write(root.join("src/lib.rs"), LIBRARY).unwrap();
}

fn plan(root: &std::path::Path, multiple: bool) -> Value {
    let mut args = vec![
        "code",
        "plan",
        "Update the fixture amount",
        "--target",
        "amount",
        "--save",
        "--json",
    ];
    if multiple {
        args.extend([
            "--write-scope",
            "src/lib.rs",
            "--write-scope",
            "src/secondary.rs",
        ]);
    }
    structured(&invoke(root, &args), 0)["data"].clone()
}

fn reply(edits: Value) -> Vec<Reply> {
    vec![
        Reply::show(SHOW_OK),
        Reply::chat(success_stream(
            json!({"edits": edits, "scope_expansion_needed": false}),
            Some((120, 42)),
        )),
    ]
}

fn configured(port: u16, extra: &str) -> tempfile::TempDir {
    let fixture = configured_project(
        port,
        &format!("[slots.executor]\nmodel = 'ollama/test-model'\n{extra}"),
    );
    repo(fixture.path());
    fixture
}

#[test]
fn generated_patch_is_scoped_against_dirty_source_and_reaches_the_apply_preview() {
    let mock = serve(reply(
        json!([{"path": "src/lib.rs", "start_line": 3, "end_line": 3, "replacement": "    43"}]),
    ));
    let project = configured(mock.port, "");
    let root = project.path();
    let saved = plan(root, false);
    let expected = structured(
        &invoke(
            &root.join("src"),
            &["code", "propose", "--output", "generated.diff", "--json"],
        ),
        0,
    );
    let result = &expected["data"];
    assert_eq!(result["coding_plan_id"], saved["task"]["task_id"]);
    assert_eq!(result["executor"]["slot"], "executor");
    assert_eq!(result["usage"]["input_tokens"], 120);
    let text = fs::read_to_string(root.join("generated.diff")).unwrap();
    assert_eq!(result["patch"]["diff"], text);
    assert!(text.contains("-    42\n+    43"));
    assert_eq!(result["patch"]["files"][0]["path"], "src/lib.rs");
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        LIBRARY
    );

    git(
        root,
        &["apply", "--check", "--unidiff-zero", "generated.diff"],
    );
    let apply = structured(
        &invoke(
            root,
            &[
                "code",
                "apply",
                "--patch",
                "generated.diff",
                "--image",
                IMAGE,
                "--preview",
                "--json",
            ],
        ),
        0,
    );
    assert_eq!(apply["data"]["patch"]["diff"], text);
    assert_ne!(
        apply["data"]["baseline"]["snapshot_sha256"],
        apply["data"]["staged"]["snapshot_sha256"]
    );
    let refused = structured(
        &invoke(
            root,
            &[
                "code",
                "apply",
                "--patch",
                "generated.diff",
                "--image",
                IMAGE,
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(refused["error"]["code"], "approval_required");

    let requests = mock.finish();
    let payload = requests[1]["messages"][1]["content"].as_str().unwrap();
    assert!(!payload.contains("PRIVATE_FIXTURE_MARKER"));
    assert!(!payload.contains("src/private.key"));
    assert!(!payload.contains("MULTIPLIER"));
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["source_ranges"][0]["path"], "src/lib.rs");
    assert_eq!(payload["source_ranges"][0]["text"], FUNCTION);

    fs::write(root.join("src/lib.rs"), LIBRARY.replace("42", "44")).unwrap();
    let refused = structured(
        &invoke(
            root,
            &["code", "propose", "--output", "stale.diff", "--json"],
        ),
        7,
    );
    assert_eq!(refused["error"]["code"], "stale_plan");
    assert!(!root.join("stale.diff").exists());
}

#[test]
fn rejects_model_scope_expansion_before_exporting_or_editing() {
    for (path, line) in [("src/secondary.rs", 1), ("src/lib.rs", 22)] {
        let mock = serve(reply(
            json!([{"path": path, "start_line": line, "end_line": line, "replacement": "    43"}]),
        ));
        let project = configured(mock.port, "");
        let root = project.path();
        plan(root, false);
        let result = structured(
            &invoke(
                root,
                &["code", "propose", "--output", "blocked.diff", "--json"],
            ),
            4,
        );
        assert_eq!(result["error"]["code"], "scope_expansion_required");
        assert!(!root.join("blocked.diff").exists());
        assert_eq!(
            fs::read_to_string(root.join("src/lib.rs")).unwrap(),
            LIBRARY
        );
        assert_eq!(
            fs::read_to_string(root.join("src/secondary.rs")).unwrap(),
            SECONDARY
        );
        assert_eq!(mock.finish().len(), 2);
    }
}

#[test]
fn generated_hunks_account_for_earlier_line_insertions() {
    let mock = serve(reply(json!([
        {"path": "src/lib.rs", "start_line": 3, "end_line": 3, "replacement": "    43"},
        {"path": "src/lib.rs", "start_line": 1, "end_line": 1, "replacement": "pub mod secondary;\n// Fixture annotation."},
    ])));
    let project = configured(mock.port, "");
    let root = project.path();
    structured(
        &invoke(
            root,
            &[
                "code",
                "Update the fixture",
                "--target",
                "src/lib.rs",
                "--output",
                "generated.diff",
                "--json",
            ],
        ),
        0,
    );
    let text = fs::read_to_string(root.join("generated.diff")).unwrap();
    assert!(text.contains("@@ -3,1 +4,1 @@"));
    git(
        root,
        &["apply", "--check", "--unidiff-zero", "generated.diff"],
    );
    assert_eq!(mock.finish().len(), 2);
}

fn multiple_file_reply() -> Vec<Reply> {
    reply(json!([
        {"path": "source-2", "start_line": 1, "end_line": 1, "replacement": "pub const MULTIPLIER: u32 = 3;\n"},
        {"path": "source-1", "start_line": 3, "end_line": 3, "replacement": "    43"}
    ]))
}

#[test]
fn multiple_file_proposal_uses_aliases_and_checks_one_combined_snapshot() {
    let mock = serve(multiple_file_reply());
    let project = configured(mock.port, "[reporting]\nredact_paths = true\n");
    let root = project.path();
    let proposal = structured(
        &invoke(
            root,
            &[
                "code",
                "Update the fixture and multiplier",
                "--target",
                "amount",
                "--write-scope",
                "src/lib.rs",
                "--write-scope",
                "src/secondary.rs",
                "--output",
                "generated.diff",
                "--json",
            ],
        ),
        0,
    );
    let id = proposal["data"]["coding_plan_id"].as_str().unwrap();
    assert_eq!(
        proposal["data"]["patch"]["files"].as_array().unwrap().len(),
        2
    );
    let apply = structured(
        &invoke(
            root,
            &[
                "code",
                "apply",
                id,
                "--patch",
                "generated.diff",
                "--image",
                IMAGE,
                "--export",
                "verified.diff",
                "--preview",
                "--json",
            ],
        ),
        0,
    );
    let baseline = apply["data"]["baseline"]["files"].as_array().unwrap();
    let staged = apply["data"]["staged"]["files"].as_array().unwrap();
    assert_eq!(
        baseline.iter().zip(staged).filter(|(a, b)| a != b).count(),
        2
    );
    assert!(!root.join("verified.diff").exists());
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        LIBRARY
    );
    assert_eq!(
        fs::read_to_string(root.join("src/secondary.rs")).unwrap(),
        SECONDARY
    );
    git(
        root,
        &["apply", "--check", "--unidiff-zero", "generated.diff"],
    );

    let requests = mock.finish();
    let prompt = requests[1]["messages"][1]["content"].as_str().unwrap();
    for path in ["src/lib.rs", "src/secondary.rs"] {
        assert!(!prompt.contains(path));
    }
    let prompt: Value = serde_json::from_str(prompt).unwrap();
    assert_eq!(prompt["write_paths"], json!(["source-1", "source-2"]));
}

#[test]
#[ignore = "requires a pinned local Rust Docker image and an active Docker daemon"]
fn generated_multi_file_patch_passes_offline_cargo_and_exports() {
    use iroute_app::{ConfigOverrides, EffectiveConfig, ProjectPaths, execution::coding_patch};
    use iroute_core::PolicyCeiling;
    use std::path::Path;

    let image = std::env::var("IROUTE_TEST_CODING_DOCKER_IMAGE").unwrap();
    let mock = serve(multiple_file_reply());
    let project = configured(mock.port, "[reporting]\nredact_paths = true\n");
    let root = project.path();
    let library = format!(
        "{LIBRARY}\n#[test]\nfn coordinated_values() {{\n    assert_eq!((amount(), secondary::MULTIPLIER), (43, 3));\n}}\n"
    );
    fs::write(root.join("src/lib.rs"), &library).unwrap();
    plan(root, true);
    structured(
        &invoke(
            root,
            &["code", "propose", "--output", "generated.diff", "--json"],
        ),
        0,
    );
    assert_eq!(mock.finish().len(), 2);
    let paths = ProjectPaths::discover(Some(root), root).unwrap();
    let config = EffectiveConfig::load(
        &paths,
        ConfigOverrides::default(),
        &PolicyCeiling::default(),
    )
    .unwrap()
    .config;
    let patch = Path::new("generated.diff");
    let preview = coding_patch::preview(&paths, &config, None, patch, &image).unwrap();
    let verified = coding_patch::verify(&paths, &config, patch, &preview, &|_| {}).unwrap();
    assert_eq!(verified.evidence().baseline_exit_code, 101);
    let receipt =
        coding_patch::export(&paths, &config, patch, Path::new("verified.diff"), verified).unwrap();
    assert_ne!(
        receipt.verification.baseline_run_id,
        receipt.verification.staged_run_id
    );
    assert_eq!(
        fs::read(&receipt.output_path).unwrap(),
        fs::read(root.join(patch)).unwrap()
    );
    assert_eq!(
        fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        library
    );
    assert_eq!(
        fs::read_to_string(root.join("src/secondary.rs")).unwrap(),
        SECONDARY
    );
    git(
        root,
        &["apply", "--check", "--unidiff-zero", "verified.diff"],
    );
}

#[test]
fn chatgpt_proposal_requires_explicit_consent_and_effective_remote_policy() {
    let project = configured(1, "");
    let root = project.path();
    let missing = structured(
        &invoke(root, &["code", "propose", "--chatgpt-preview", "--json"]),
        2,
    );
    assert_eq!(missing["error"]["code"], "invalid_arguments");
    let denied = structured(
        &invoke(
            root,
            &[
                "--profile",
                "local-only",
                "code",
                "propose",
                "--chatgpt-preview",
                "--allow-remote",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(denied["error"]["code"], "policy_denied");
}
