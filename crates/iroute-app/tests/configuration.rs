use std::fs;

use iroute_app::{ConfigOverrides, EffectiveConfig, ExecutionOverrides, ProjectPaths};
use iroute_core::{Budget, Effort, PolicyCeiling, Profile, Sandbox};
use tempfile::TempDir;
use toml::Value;

fn layered_fixture() -> (TempDir, ProjectPaths) {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("user.toml");
    let paths = ProjectPaths::new(root.path().to_owned(), Some(user.clone()));
    fs::create_dir(paths.project.parent().unwrap()).unwrap();
    fs::write(
        user,
        r#"schema_version = 1
[execution]
effort = "low"
[slots.worker]
model = "local/worker"
fallback = ["local/one", "local/two"]
[providers.local]
type = "ollama"
endpoint = "http://127.0.0.1:11434"
"#,
    )
    .unwrap();
    fs::write(
        &paths.project,
        r#"schema_version = 1
[execution]
effort = "high"
[security]
sandbox = "restricted-full-access"
allow_network_for_tools = true
[slots.worker]
fallback = ["local/three"]
[providers.local]
endpoint = "http://127.0.0.1:11435"
"#,
    )
    .unwrap();
    fs::write(
        &paths.local,
        "schema_version = 1\n[execution]\neffort = 'max'\n",
    )
    .unwrap();
    (root, paths)
}

#[test]
fn precedence_is_ordered_and_traces_the_mandatory_ceiling() {
    let (_root, paths) = layered_fixture();
    let overrides = ConfigOverrides {
        environment: ExecutionOverrides {
            effort: Some(Effort::Low),
            ..ExecutionOverrides::default()
        },
        session: ExecutionOverrides {
            effort: Some(Effort::Auto),
            ..ExecutionOverrides::default()
        },
        cli: ExecutionOverrides {
            effort: Some(Effort::Medium),
            ..ExecutionOverrides::default()
        },
        task: ExecutionOverrides {
            effort: Some(Effort::Max),
            profile: Some(Profile::Performance),
            ..ExecutionOverrides::default()
        },
    };
    let policy = PolicyCeiling {
        require_local_only: true,
        max_budget: Some(Budget {
            max_model_calls: 10,
            max_total_tokens: 1000,
            max_api_cost_usd: 0.0,
            max_wall_time_seconds: 30,
        }),
        max_sandbox: Sandbox::ReadOnly,
        ..PolicyCeiling::default()
    };
    let result = EffectiveConfig::load(&paths, overrides, &policy).unwrap();

    let efforts: Vec<_> = result
        .explain("execution.effort")
        .unwrap()
        .iter()
        .map(|change| change.value.as_str().unwrap())
        .collect();
    // The first entry is the built-in default, which is `auto`.
    assert_eq!(
        efforts,
        ["auto", "low", "high", "max", "low", "auto", "medium", "max"]
    );
    assert_eq!(result.config.execution.effort, Effort::Max);
    assert_eq!(result.config.execution.profile, Profile::LocalOnly);
    assert_eq!(result.config.security.sandbox, Sandbox::ReadOnly);
    assert!(!result.config.security.allow_network_for_tools);
    assert_eq!(result.config.budget.max_model_calls, 10);
    assert_eq!(result.config.budget.max_total_tokens, 1000);
    assert_eq!(result.config.budget.max_api_cost_usd, 0.0);
    assert_eq!(result.config.budget.max_wall_time_seconds, 30);
    assert_eq!(
        result
            .explain("execution.profile")
            .unwrap()
            .last()
            .unwrap()
            .value,
        Value::String("local-only".into())
    );
    assert_eq!(result.config.slots.worker.model, "local/worker");
    assert_eq!(result.config.slots.worker.fallback, ["local/three"]);
    assert_eq!(result.config.providers["local"].kind, "ollama");
    assert_eq!(
        result.config.providers["local"].endpoint.as_deref(),
        Some("http://127.0.0.1:11435")
    );
}

#[test]
fn malformed_or_unsupported_lower_layers_cannot_hide_behind_an_override() {
    let (_root, paths) = layered_fixture();
    for text in [
        "[execution]\neffort = 'low'\n",
        "schema_version = 2\n",
        "schema_version = 1\n[execution]\nprofile = 'faster'\n",
        "schema_version = 1\n[execution]\neffort = 'huge'\n",
        "schema_version = 1\n[execution]\nreasoning = ''\n",
        "schema_version = 1\n[execution]\nmax_parallel_tasks = 129\n",
        "schema_version = 1\n[execution]\nmax_parallel_tasks = 1.5\n",
        "schema_version = 1\n[budget]\nmax_api_cost_usd = nan\n",
        "schema_version = 1\n[budget]\nmax_model_calls = 0\n",
        "schema_version = 1\n[security]\napi_key = 'example-secret'\n",
    ] {
        fs::write(paths.user.as_ref().unwrap(), text).unwrap();
        let error = EffectiveConfig::load(
            &paths,
            ConfigOverrides::default(),
            &PolicyCeiling::default(),
        )
        .err()
        .expect("invalid configuration must fail");
        assert!(!error.to_string().contains("example-secret"));
    }
}

#[test]
fn guided_setup_writes_the_model_and_effort_only_when_chosen() {
    let root = tempfile::tempdir().unwrap();
    let paths = ProjectPaths::new(root.path().to_owned(), Some(root.path().join("user.toml")));
    iroute_app::init(&paths, false).unwrap();
    let read =
        || -> Value { toml::from_str(&fs::read_to_string(&paths.project).unwrap()).unwrap() };
    let worker = |written: &Value| {
        written
            .get("slots")
            .and_then(|slots| slots.get("worker"))
            .cloned()
    };
    let effort = |written: &Value| {
        written
            .get("execution")
            .and_then(|table| table.get("effort"))
            .cloned()
    };

    iroute_app::settings::setup_ollama(&paths, None, None, true).unwrap();
    let written = read();
    assert_eq!(
        written["providers"]["ollama"]["type"].as_str(),
        Some("ollama")
    );
    assert_eq!(worker(&written), None);
    assert_eq!(effort(&written), None);

    iroute_app::settings::setup_ollama(&paths, Some("ollama/m"), Some(Effort::High), true).unwrap();
    let written = read();
    assert_eq!(
        written["slots"]["worker"]["model"].as_str(),
        Some("ollama/m")
    );
    assert_eq!(written["execution"]["effort"].as_str(), Some("high"));

    iroute_app::settings::setup_ollama(&paths, Some("auto"), Some(Effort::Auto), true).unwrap();
    let written = read();
    assert_eq!(written["slots"]["worker"]["model"].as_str(), Some("auto"));
    assert_eq!(written["execution"]["effort"].as_str(), Some("auto"));

    assert!(iroute_app::settings::setup_ollama(&paths, Some("not-qualified"), None, true).is_err());
}
