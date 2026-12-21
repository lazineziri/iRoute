use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

mod workflow;

fn spec_fixture(folder: &str, path: &str) -> Option<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(folder)
        .join(path);
    match fs::read_to_string(&path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("Could not read {}: {error}", path.display()),
    }
}

const BINARY: &str = env!("CARGO_BIN_EXE_iroute");

fn command(project: &Path) -> Command {
    let mut command = Command::new(BINARY);
    command
        .current_dir(project)
        .env("HOME", project.join("test-home"))
        .env("XDG_CONFIG_HOME", project.join("test-user-config"))
        .env_remove("IROUTE_PROFILE")
        .env_remove("IROUTE_EFFORT")
        .env_remove("IROUTE_REASONING");
    command
}

fn invoke(project: &Path, args: &[&str]) -> Output {
    command(project).args(args).output().unwrap()
}

fn structured(output: &Output, exit: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(exit),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["schema_version"], 1);
    if exit == 0 {
        assert_eq!(value["status"], "ok");
        assert!(output.stderr.is_empty());
    } else {
        assert_eq!(value["status"], "error");
        assert!(!output.stderr.is_empty());
    }
    value
}

#[test]
fn help_and_version_support_human_and_machine_readers() {
    let project = tempfile::tempdir().unwrap();
    for args in [
        &["version", "--json"][..],
        &["--version", "--json"][..],
        &["config", "--version", "--json"][..],
    ] {
        let output = structured(&invoke(project.path(), args), 0);
        assert_eq!(output["data"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(output["data"]["os"], std::env::consts::OS);
    }
    let output = invoke(project.path(), &["help", "config", "explain"]);
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("execution.profile"));
    let output = structured(&invoke(project.path(), &["help", "config", "--json"]), 0);
    assert!(output["data"]["help"].as_str().unwrap().contains("explain"));
}

#[test]
fn sandbox_tool_requires_terminal_approval_before_opening_project_state() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let list = structured(&invoke(root, &["tools", "list", "--json"]), 0);
    assert!(
        list["data"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["id"] == "cargo-test" && tool["requires_approval"] == true)
    );
    let error = structured(
        &invoke(
            root,
            &[
                "run",
                "Run tests",
                "--tool",
                "cargo-test",
                "--non-interactive",
                "--json",
            ],
        ),
        4,
    );
    assert_eq!(error["error"]["code"], "approval_required");
    let dry_run = structured(
        &invoke(
            root,
            &["tools", "test", "cargo-test", "--dry-run", "--json"],
        ),
        2,
    );
    assert_eq!(dry_run["error"]["code"], "invalid_arguments");
    assert!(!root.join(".iroute").exists());
}

#[test]
fn every_planned_command_family_parses_with_its_documented_arguments() {
    let project = tempfile::tempdir().unwrap();
    let cases: &[&[&str]] = &[
        &[
            "config",
            "set",
            "execution.effort",
            "low",
            "--scope",
            "project-local",
        ],
        &["config", "unset", "execution.effort", "--scope", "user"],
        &["config", "edit", "--scope", "project"],
        &[
            "reports",
            "export",
            "run-1",
            "--format",
            "md",
            "--output",
            "report.md",
        ],
    ];
    for args in cases {
        let mut invocation = vec!["--json"];
        invocation.extend_from_slice(args);
        assert_eq!(
            structured(&invoke(project.path(), &invocation), 8)["error"]["code"],
            "not_implemented",
            "{args:?}"
        );
    }
    let modules = [
        "modules",
        "enable",
        "test.workflow",
        "--scope",
        "user",
        "--json",
    ];
    assert_eq!(
        structured(&invoke(project.path(), &modules), 8)["error"]["code"],
        "feature_disabled"
    );
    let login = invoke(project.path(), &["auth", "login", "chatgpt", "--json"]);
    let (exit, code) = if cfg!(target_os = "macos") {
        (4, "approval_required")
    } else {
        (8, "feature_disabled")
    };
    assert_eq!(structured(&login, exit)["error"]["code"], code);
    assert_eq!(project.path().read_dir().unwrap().count(), 0);
}

#[test]
fn chatgpt_test_obeys_local_only_policy_before_using_credentials() {
    let project = tempfile::tempdir().unwrap();
    let result = invoke(
        project.path(),
        &[
            "auth",
            "test",
            "chatgpt",
            "--profile",
            "local-only",
            "--json",
        ],
    );
    assert_eq!(structured(&result, 4)["error"]["code"], "policy_denied");
    assert_eq!(project.path().read_dir().unwrap().count(), 0);
}

#[test]
fn chatgpt_preview_requires_explicit_remote_opt_in_and_respects_policy() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    for extra in [
        &[][..],
        &["--allow-remote", "--budget-usd", "0"][..],
        &["--allow-remote", "--verify-with", "architect"][..],
    ] {
        let mut args = vec!["run", "Draft a report", "--chatgpt-preview", "--json"];
        args.extend_from_slice(extra);
        assert_eq!(
            structured(&invoke(root, &args), 2)["error"]["code"],
            "invalid_arguments"
        );
    }
    for policy in [["--approval", "never"], ["--profile", "local-only"]] {
        let mut args = vec![
            "run",
            "Draft a report",
            "--chatgpt-preview",
            "--allow-remote",
            "--json",
        ];
        args.extend_from_slice(&policy);
        assert_eq!(
            structured(&invoke(root, &args), 4)["error"]["code"],
            "policy_denied"
        );
    }
    assert!(!root.join(".iroute").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn chatgpt_preview_refuses_credential_like_input_before_opening_keychain() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    structured(&invoke(root, &["init", "--json"]), 0);
    fs::write(
        root.join("example.txt"),
        "Authorization: Bearer fixture-credential-for-policy-test\n",
    )
    .unwrap();
    let result = invoke(
        root,
        &[
            "run",
            "Summarize the note",
            "--input",
            "example.txt",
            "--chatgpt-preview",
            "--allow-remote",
            "--json",
        ],
    );
    let data = structured(&result, 4);
    assert_eq!(data["error"]["code"], "policy_denied");
    assert!(
        data["error"]["message"]
            .as_str()
            .unwrap()
            .contains("credentials")
    );
    assert!(!root.join(".iroute/artifacts").exists());
}

#[test]
fn global_flags_override_environment_without_persisting() {
    let project = tempfile::tempdir().unwrap();
    let mut invocation = command(project.path());
    let result = invocation
        .env("IROUTE_EFFORT", "low")
        .args([
            "config",
            "show",
            "--effective",
            "--project",
            project.path().to_str().unwrap(),
            "--profile",
            "economy",
            "--effort",
            "max",
            "--reasoning",
            "vendor_high",
            "--non-interactive",
            "--quiet",
            "--verbose",
            "--no-color",
            "--json",
        ])
        .output()
        .unwrap();
    let config = &structured(&result, 0)["data"]["config"];
    assert_eq!(config["execution"]["profile"], "economy");
    assert_eq!(config["execution"]["effort"], "max");
    assert_eq!(config["execution"]["reasoning"], "vendor_high");
    let trace = command(project.path())
        .env("IROUTE_EFFORT", "low")
        .args([
            "--effort",
            "max",
            "config",
            "explain",
            "execution.effort",
            "--json",
        ])
        .output()
        .unwrap();
    let result = structured(&trace, 0);
    assert_eq!(
        result["data"]["history"][1]["origin"]["scope"],
        "environment"
    );
    assert_eq!(result["data"]["history"][2]["origin"]["scope"], "cli");
    assert_eq!(project.path().read_dir().unwrap().count(), 0);
}

#[test]
fn invalid_arguments_get_a_clean_machine_error_without_echoing_inputs() {
    let project = tempfile::tempdir().unwrap();
    let cases: &[&[&str]] = &[
        &["--unknown-sensitive-placeholder"],
        &["--effort", "sensitive-placeholder", "config", "show"],
        &["--profile", "sensitive-placeholder", "config", "show"],
        &["--reasoning", "invalid value", "config", "show"],
        &["reports", "show", "--latest", "--run", "run-1"],
        &["tools", "test", "test-tool"],
        &["run", "example", "--budget-usd", "inf"],
    ];
    for args in cases {
        let mut invocation = vec!["--json"];
        invocation.extend_from_slice(args);
        let output = invoke(project.path(), &invocation);
        assert_eq!(structured(&output, 2)["error"]["code"], "invalid_arguments");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("sensitive-placeholder"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive-placeholder"));
    }
}

#[test]
fn init_preserves_files_until_force_and_discovery_finds_the_project() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(root.join(".gitignore"), b"build/\r\n# Existing rule").unwrap();
    let first = structured(&invoke(root, &["init", "--json"]), 0);
    assert_eq!(first["data"]["config"], "created");
    let ignore = fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(ignore.starts_with("build/\r\n# Existing rule\r\n"));
    assert!(ignore.contains("/.iroute/config.local.toml\r\n"));
    assert!(ignore.contains("/.iroute/state.db*\r\n"));
    assert!(ignore.contains("/.iroute/artifacts/\r\n"));
    let config = root.join(".iroute/config.toml");
    let custom = "schema_version = 1\n[execution]\neffort = 'low'\n";
    fs::write(&config, custom).unwrap();
    let second = structured(&invoke(root, &["init", "--json"]), 0);
    assert_eq!(second["data"]["config"], "preserved");
    assert_eq!(second["data"]["gitignore_updated"], false);
    assert_eq!(fs::read_to_string(&config).unwrap(), custom);
    assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), ignore);

    let child = root.join("subdir");
    fs::create_dir(&child).unwrap();
    let get = structured(
        &invoke(
            &child,
            &["config", "get", "execution.effort", "--effective", "--json"],
        ),
        0,
    );
    assert_eq!(get["data"]["value"], "low");
    let paths = structured(&invoke(&child, &["config", "path", "--json"]), 0);
    assert_eq!(paths["data"]["files"][1]["exists"], true);
    assert_eq!(paths["data"]["files"][2]["exists"], false);

    let forced = structured(&invoke(root, &["init", "--force", "--json"]), 0);
    assert_eq!(forced["data"]["config"], "replaced");
    assert!(!fs::read_to_string(config).unwrap().contains("effort"));
    assert_eq!(
        structured(&invoke(root, &["config", "validate", "--json"]), 0)["data"]["valid"],
        true
    );
}

#[test]
fn concurrent_initialization_keeps_a_single_ignore_block_and_valid_config() {
    let project = tempfile::tempdir().unwrap();
    let args = ["init", "--json"];
    let children: Vec<_> = (0..4)
        .map(|_| {
            command(project.path())
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        structured(&child.wait_with_output().unwrap(), 0);
    }
    let ignore = fs::read_to_string(project.path().join(".gitignore")).unwrap();
    assert_eq!(ignore.matches("/.iroute/config.local.toml").count(), 1);
    structured(
        &invoke(project.path(), &["config", "validate", "--json"]),
        0,
    );
}

#[cfg(unix)]
#[test]
fn init_refuses_linked_metadata_and_ignore_files() {
    use std::os::unix::fs::symlink;

    let outside = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let linked = project.path().join(".iroute");
    symlink(outside.path(), &linked).unwrap();
    assert_eq!(
        structured(&invoke(project.path(), &["init", "--force", "--json"]), 2)["error"]["code"],
        "invalid_config"
    );
    assert_eq!(outside.path().read_dir().unwrap().count(), 0);
    fs::remove_file(linked).unwrap();

    let target = outside.path().join("sentinel");
    fs::write(&target, "preserve me").unwrap();
    let ignore = project.path().join(".gitignore");
    symlink(&target, &ignore).unwrap();
    structured(&invoke(project.path(), &["init", "--force", "--json"]), 2);
    assert_eq!(fs::read_to_string(&target).unwrap(), "preserve me");
    assert!(!project.path().join(".iroute").exists());

    fs::remove_file(&ignore).unwrap();
    fs::hard_link(&target, &ignore).unwrap();
    structured(&invoke(project.path(), &["init", "--json"]), 2);
    assert_eq!(fs::read_to_string(target).unwrap(), "preserve me");
}

#[test]
fn diagnostics_are_read_only_and_do_not_claim_provider_readiness() {
    let project = tempfile::tempdir().unwrap();
    for args in [
        &["doctor", "--json"][..],
        &["setup", "--check", "--non-interactive", "--json"][..],
    ] {
        let output = structured(&invoke(project.path(), args), 0);
        let data = &output["data"];
        assert_eq!(data["initialized"], false);
        assert_eq!(data["providers"]["status"], "not_configured");
        assert_eq!(data["capabilities"]["tool_sandbox"], false);
        assert_eq!(data["readiness"]["session_goal"], "not_initialized");
        assert_eq!(data["readiness"]["providers"], serde_json::json!([]));
        assert_eq!(data["readiness"]["effort"], "auto");
    }
    assert_eq!(project.path().read_dir().unwrap().count(), 0);
}

#[test]
fn generated_configuration_agrees_with_the_cli() {
    let project = tempfile::tempdir().unwrap();
    structured(&invoke(project.path(), &["init", "--json"]), 0);
    let config = project.path().join(".iroute/config.toml");
    let generated = fs::read_to_string(&config)
        .unwrap()
        .parse::<toml::Table>()
        .unwrap();
    let generated = serde_json::to_value(generated).unwrap();
    assert_eq!(generated["schema_version"], 1);
    structured(
        &invoke(project.path(), &["config", "validate", "--json"]),
        0,
    );

    let Some(schema) = spec_fixture("iroute-2.0-spec", "schemas/config.schema.json") else {
        return;
    };
    let schema: Value = serde_json::from_str(&schema).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    validator.validate(&generated).unwrap();
    let Some(example) = spec_fixture("iroute-2.0-spec", "examples/config.example.toml") else {
        return;
    };
    let example_json = serde_json::to_value(example.parse::<toml::Table>().unwrap()).unwrap();
    validator.validate(&example_json).unwrap();
    fs::write(config, example).unwrap();
    let result = structured(&invoke(project.path(), &["config", "show", "--json"]), 0);
    validator.validate(&result["data"]["config"]).unwrap();
    let doctor = structured(&invoke(project.path(), &["doctor", "--json"]), 0);
    assert_eq!(
        doctor["data"]["providers"]["status"],
        "configured_unchecked"
    );
}

#[test]
fn credential_material_is_not_printed_in_success_or_error_output() {
    const SECRET: &str = "secret-material-fixture";
    let project = tempfile::tempdir().unwrap();
    let cfg = project.path().join(".iroute/config.toml");
    structured(&invoke(project.path(), &["init", "--json"]), 0);

    fs::write(
        &cfg,
        format!("schema_version = 1\n[providers.api]\ntype = 'example-api'\nauth_ref = 'credential-store:{SECRET}'\n"),
    ).unwrap();
    for args in [
        &["config", "show", "--json"][..],
        &["config", "get", "providers.api.auth_ref", "--json"][..],
        &["config", "explain", "providers.api.auth_ref", "--json"][..],
    ] {
        let output = invoke(project.path(), args);
        structured(&output, 0);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("[redacted]"));
        assert!(!stdout.contains(SECRET));
    }

    for body in [
        format!("auth_ref = 'sk-{SECRET}'"),
        format!("endpoint = 'https://user:{SECRET}@example.org'"),
        format!("endpoint = 'https://example.org/?token={SECRET}'"),
        format!("api_key = '{SECRET}'"),
        format!("auth_ref = '{SECRET}"),
    ] {
        fs::write(
            &cfg,
            format!("schema_version = 1\n[providers.api]\ntype = 'example-api'\n{body}\n"),
        )
        .unwrap();
        let output = invoke(project.path(), &["config", "validate", "--json"]);
        assert_eq!(structured(&output, 2)["error"]["code"], "invalid_config");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SECRET));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(SECRET));
    }
}

#[test]
fn diagnostics_text_ends_with_the_setup_checklist_and_slots() {
    let project = tempfile::tempdir().unwrap();
    let output = invoke(project.path(), &["setup", "--check", "--non-interactive"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.starts_with("Project  "), "{text}");
    assert!(
        text.ends_with(
            "Tool sandbox readiness unchecked.\n\
             Setup   x project not initialized   x no provider configured\n\
             Slots   architect  auto        executor  auto\n        worker     auto        scout     auto\n"
        ),
        "{text}"
    );

    structured(&invoke(project.path(), &["init", "--json"]), 0);
    let output = invoke(project.path(), &["status"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    let checklist = text
        .find("Setup   ok project   x no provider configured\nSlots   architect  auto")
        .unwrap_or_else(|| panic!("no checklist in: {text}"));
    assert!(checklist < text.find("Active runs").unwrap(), "{text}");
    assert!(!text.contains('\u{1b}'));
}

#[cfg(unix)]
#[test]
fn diagnostics_filter_control_characters_out_of_the_project_path() {
    let parent = tempfile::tempdir().unwrap();
    let project = parent.path().join("ev\u{1b}[2Jil\u{202e}");
    std::fs::create_dir(&project).unwrap();
    for arguments in [
        &["setup", "--check", "--non-interactive"][..],
        &["doctor", "--verbose"][..],
    ] {
        let output = invoke(&project, arguments);
        assert!(output.status.success(), "{arguments:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("ev[2Jil"), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(!text.contains('\u{202e}'), "{text:?}");
    }
}

#[test]
fn effort_show_states_a_limit_only_for_a_fixed_level() {
    let project = tempfile::tempdir().unwrap();
    structured(&invoke(project.path(), &["init", "--json"]), 0);
    let shown = structured(&invoke(project.path(), &["effort", "show", "--json"]), 0);
    assert_eq!(shown["data"]["effort"], "auto");
    assert!(shown["data"]["max_output_tokens"].is_null());
    assert_eq!(
        shown["data"]["follows_task"],
        json!({"low": 512, "medium": 1024, "high": 1536, "max": 2048})
    );
    let set = structured(
        &invoke(project.path(), &["effort", "set", "high", "--json"]),
        0,
    );
    assert_eq!(
        set["data"],
        json!({"effort": "high", "max_output_tokens": 1536})
    );
}
