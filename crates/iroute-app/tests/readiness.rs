use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use iroute_app::{
    ConfigOverrides, EffectiveConfig, ProjectPaths,
    readiness::{ProviderState, SessionGoal, Warning, readiness},
};
use iroute_core::{Config, Effort, PolicyCeiling, Position};
use tempfile::TempDir;

/// A project whose config is `project` (none means it was never initialized)
/// and whose user config is `user`.
fn fixture(project: Option<&str>, user: &str) -> (TempDir, ProjectPaths, Config) {
    let root = tempfile::tempdir().unwrap();
    let user_path = root.path().join("user.toml");
    fs::write(&user_path, format!("schema_version = 1\n{user}")).unwrap();
    let paths = ProjectPaths::new(root.path().to_owned(), Some(user_path));
    if let Some(project) = project {
        fs::create_dir(paths.project.parent().unwrap()).unwrap();
        fs::write(&paths.project, format!("schema_version = 1\n{project}")).unwrap();
    }
    let config = EffectiveConfig::load(
        &paths,
        ConfigOverrides::default(),
        &PolicyCeiling::default(),
    )
    .unwrap()
    .config;
    (root, paths, config)
}

fn ollama(port: u16) -> String {
    format!("[providers.ollama]\ntype = \"ollama\"\nendpoint = \"http://127.0.0.1:{port}\"\n")
}

/// Answers one `/api/tags` request with `models`, then stops.
fn tags_server(models: &[&str]) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = format!(
        "{{\"models\":[{}]}}",
        models
            .iter()
            .map(|name| format!("{{\"name\":\"{name}\"}}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 2048];
        let _ = stream.read(&mut request);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    port
}

fn refused_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn a_reachable_local_provider_makes_a_session_goal_ready() {
    let port = tags_server(&["big", "small"]);
    let (_root, paths, config) = fixture(Some(&ollama(port)), "");
    let report = readiness(&paths, &config, true).unwrap();
    assert!(report.initialized);
    assert_eq!(report.providers.len(), 1);
    assert_eq!(report.providers[0].id, "ollama");
    assert_eq!(report.providers[0].kind, "ollama");
    assert_eq!(report.providers[0].state, ProviderState::Ready);
    assert_eq!(report.providers[0].models, Some(2));
    assert_eq!(report.session_goal, SessionGoal::Ready);
    assert!(!report.remote_run);
    assert_eq!(report.effort, Effort::Auto);
    assert!(report.warnings.is_empty());
    assert_eq!(report.slots.len(), 4);
    assert!(
        report
            .slots
            .iter()
            .all(|slot| slot.binding == "auto" && slot.provider_configured)
    );
}

#[test]
fn a_single_model_is_a_warning() {
    let port = tags_server(&["only"]);
    let (_root, paths, config) = fixture(Some(&ollama(port)), "");
    let report = readiness(&paths, &config, true).unwrap();
    assert_eq!(report.session_goal, SessionGoal::Ready);
    assert_eq!(report.warnings, [Warning::SingleModel]);
}

#[test]
fn a_provider_with_no_models_is_reported_as_such() {
    let port = tags_server(&[]);
    let (_root, paths, config) = fixture(Some(&ollama(port)), "");
    let report = readiness(&paths, &config, true).unwrap();
    assert_eq!(report.providers[0].state, ProviderState::Ready);
    assert_eq!(report.providers[0].models, Some(0));
    assert_eq!(report.session_goal, SessionGoal::NoLocalModel);
    assert!(report.warnings.is_empty());
}

#[test]
fn a_refused_connection_is_a_checklist_line_not_an_error() {
    let (_root, paths, config) = fixture(Some(&ollama(refused_port())), "");
    let report = readiness(&paths, &config, true).unwrap();
    assert_eq!(report.providers[0].state, ProviderState::Unreachable);
    assert_eq!(report.providers[0].models, None);
    assert_eq!(report.session_goal, SessionGoal::LocalProviderUnreachable);
    assert_eq!(
        report.warnings,
        [Warning::ProviderUnreachable {
            id: "ollama".into()
        }]
    );
}

#[test]
fn a_provider_that_never_answers_cannot_hold_the_report_past_the_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release, held) = mpsc::channel::<()>();
    thread::spawn(move || {
        let connection = listener.accept();
        let _ = held.recv_timeout(Duration::from_secs(30));
        drop(connection);
    });
    let (_root, paths, config) = fixture(Some(&ollama(port)), "");
    let started = Instant::now();
    let report = readiness(&paths, &config, true).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(7),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(report.providers[0].state, ProviderState::Unreachable);
    assert_eq!(report.session_goal, SessionGoal::LocalProviderUnreachable);
    let _ = release.send(());
}

#[test]
fn without_probing_nothing_is_contacted() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (_root, paths, config) = fixture(Some(&ollama(port)), "");
    let report = readiness(&paths, &config, false).unwrap();
    assert_eq!(report.providers[0].state, ProviderState::Unchecked);
    assert_eq!(report.session_goal, SessionGoal::Unchecked);
    assert!(report.warnings.is_empty());
    listener.set_nonblocking(true).unwrap();
    assert!(listener.accept().is_err(), "the provider was contacted");
}

#[test]
fn an_uninitialized_project_cannot_run_a_session_goal() {
    let (_root, paths, config) = fixture(None, &ollama(refused_port()));
    let report = readiness(&paths, &config, false).unwrap();
    assert!(!report.initialized);
    assert_eq!(report.session_goal, SessionGoal::NotInitialized);
}

#[test]
fn profile_conditions_are_reported_before_providers() {
    let manual = format!(
        "[execution]\nprofile = \"manual\"\n{}",
        ollama(refused_port())
    );
    let (_root, paths, config) = fixture(Some(&manual), "");
    assert_eq!(
        readiness(&paths, &config, false).unwrap().session_goal,
        SessionGoal::ManualNeedsPinnedWorker
    );

    let pinned = format!(
        "[execution]\nprofile = \"manual\"\n[slots.worker]\nmodel = \"ollama/m\"\n{}",
        ollama(refused_port())
    );
    let (_root, paths, config) = fixture(Some(&pinned), "");
    assert_eq!(
        readiness(&paths, &config, false).unwrap().session_goal,
        SessionGoal::Unchecked
    );

    let local_only = format!(
        "[execution]\nprofile = \"local-only\"\n{}",
        ollama(refused_port())
    );
    let (_root, paths, config) = fixture(Some(&local_only), "");
    assert_eq!(
        readiness(&paths, &config, true).unwrap().session_goal,
        SessionGoal::LocalOnlyNeedsIsolatedRuntime
    );
}

#[test]
fn an_api_only_setup_can_run_remotely_but_not_in_a_session() {
    let (_root, paths, config) = fixture(
        Some(""),
        "[providers.openai]\ntype = \"openai-api\"\nauth_ref = \"credential-store:openai\"\n",
    );
    let report = readiness(&paths, &config, true).unwrap();
    assert_eq!(report.providers[0].kind, "openai-api");
    assert_eq!(report.providers[0].state, ProviderState::Unchecked);
    assert_eq!(report.session_goal, SessionGoal::NoLocalProvider);
    assert!(report.remote_run);
}

#[test]
fn no_provider_at_all_is_reported() {
    let (_root, paths, config) = fixture(Some(""), "");
    let report = readiness(&paths, &config, true).unwrap();
    assert!(report.providers.is_empty());
    assert_eq!(report.session_goal, SessionGoal::NoLocalProvider);
    assert!(!report.remote_run);
}

#[test]
fn a_slot_pinned_to_a_missing_provider_and_a_fixed_effort_are_warnings() {
    let project = format!(
        "[execution]\neffort = \"medium\"\n[slots.worker]\nmodel = \"missing/model\"\n{}",
        ollama(refused_port())
    );
    let (_root, paths, config) = fixture(Some(&project), "");
    let report = readiness(&paths, &config, false).unwrap();
    assert_eq!(
        report.warnings,
        [
            Warning::SlotProviderMissing {
                position: Position::Worker
            },
            Warning::EffortFixed {
                effort: Effort::Medium
            },
        ]
    );
    let worker = report
        .slots
        .iter()
        .find(|slot| slot.position == Position::Worker)
        .unwrap();
    assert_eq!(worker.binding, "missing/model");
    assert!(!worker.provider_configured);
}

#[test]
fn the_report_serializes_with_snake_case_states() {
    let (_root, paths, config) = fixture(None, "");
    let json = serde_json::to_value(readiness(&paths, &config, false).unwrap()).unwrap();
    assert_eq!(json["session_goal"], "not_initialized");
    assert_eq!(json["initialized"], false);
    assert_eq!(json["providers"], serde_json::json!([]));
    assert_eq!(json["effort"], "auto");
    assert_eq!(json["slots"][0]["position"], "architect");
    assert_eq!(json["slots"][0]["binding"], "auto");
}
