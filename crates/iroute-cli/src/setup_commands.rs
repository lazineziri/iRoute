use std::{
    fmt::Write as _,
    io::{self, Write as _},
};

use iroute_app::{EffectiveConfig, ProjectPaths, execution::history, routing, settings};
use iroute_core::{Approval, Profile, Provider, Sandbox};
use serde_json::{Value, json};

use crate::{
    Failure, Response, chatgpt_auth, diagnostics,
    grammar::{GraphFormat, PermissionKey, Permissions, Tasks, parse_effort},
    json_value, terminal_confirmation,
    terminal_session::terminal_text,
};

pub fn setup(
    paths: &ProjectPaths,
    load: impl Fn() -> Result<EffectiveConfig, Failure>,
    non_interactive: bool,
    style: crate::render::Style,
) -> Result<Response, Failure> {
    terminal_confirmation::require_terminal(
        non_interactive,
        "Guided setup needs a terminal. Use 'iroute setup --check' for read-only diagnostics.",
    )?;
    let mut effective = load()?;
    let root = terminal_text(&paths.root.display().to_string());
    let initialized = paths.config_files()?[1].exists;
    if !initialized
        && !terminal_confirmation::confirm(
            &format!("Set up iRoute in {root}"),
            "Type 'init' to create iRoute project settings, or press Enter to cancel. ",
            "init",
        )?
    {
        return Err(declined());
    }
    let selection = ask(
        "Provider\n  1  Ollama on this machine\n  2  Sign in with ChatGPT on macOS\n  0  Keep provider settings\nSelect [0] ",
    )?;
    match selection.as_str() {
        "" | "0" => {
            if !initialized {
                iroute_app::init(paths, false)?;
            }
        }
        "1" => {
            let existing = effective.config.providers.get("ollama");
            if existing.is_some_and(|provider| provider.kind != "ollama") {
                return Err(Failure::invalid_arguments(
                    "The 'ollama' name belongs to another provider. Use 'iroute providers' to configure it.",
                ));
            }
            if effective.config.execution.profile == Profile::LocalOnly {
                return Err(Failure::new(
                    4,
                    "policy_denied",
                    "Strict local-only requires an isolated model runtime. Select a compatible provider through 'iroute providers'.",
                ));
            }
            let register = existing.is_none();
            if register {
                effective.config.providers.insert(
                    "ollama".into(),
                    Provider {
                        kind: "ollama".into(),
                        endpoint: None,
                        image: None,
                        auth_ref: None,
                        models: Vec::new(),
                    },
                );
            }
            let models = routing::discovered_models(paths, &effective.config, "ollama", None)?;
            if models.is_empty() {
                return Err(Failure::new(
                    3,
                    "provider_unavailable",
                    "Ollama has no eligible local model. Add one in Ollama, then rerun setup.",
                ));
            };
            let mut prompt = String::from("Available models\n");
            for model in &models {
                let _ = writeln!(prompt, "  {}", terminal_text(&model.id));
            }
            // An empty answer leaves the setting alone, which keeps it on
            // `auto` in a new project: each task then picks its own model
            // and effort. The brackets show what the empty answer keeps.
            prompt.push_str(&model_prompt(&effective.config.slots.worker.model));
            let model = ask(&prompt)?;
            if !model.is_empty() && model != "auto" && !models.iter().any(|entry| entry.id == model)
            {
                return Err(Failure::invalid_arguments(
                    "Choose auto or a listed provider-qualified model ID.",
                ));
            }
            let input = ask(&effort_prompt(effective.config.execution.effort))?;
            let effort = if input.is_empty() {
                None
            } else {
                Some(parse_effort(&input).map_err(Failure::invalid_arguments)?)
            };
            if !initialized {
                iroute_app::init(paths, false)?;
            }
            settings::setup_ollama(
                paths,
                (!model.is_empty()).then_some(model.as_str()),
                effort,
                register,
            )?;
        }
        "2" => {
            if effective.config.execution.profile == Profile::LocalOnly
                || effective.config.security.approval == Approval::Never
            {
                return Err(Failure::new(
                    4,
                    "policy_denied",
                    "The effective policy disallows ChatGPT sign-in.",
                ));
            }
            let _ = chatgpt_auth::login("default", false, false)?;
            if !initialized {
                iroute_app::init(paths, false)?;
            }
            eprintln!(
                "Use 'iroute run --chatgpt-preview --allow-remote' for subscription reports."
            );
        }
        _ => return Err(Failure::invalid_arguments("Choose 0, 1, or 2.")),
    }
    diagnostics(paths, &load()?, false, style, true)
}

/// The worker model question. The brackets show what an empty answer keeps.
fn model_prompt(current: &str) -> String {
    if current == "auto" {
        "Worker model [auto] ".to_owned()
    } else {
        format!(
            "Worker model [{}] (type auto to let iRoute choose) ",
            terminal_text(current)
        )
    }
}

/// The effort question. The brackets show what an empty answer keeps.
fn effort_prompt(current: iroute_core::Effort) -> String {
    if current == iroute_core::Effort::Auto {
        "Default effort [auto] (auto, low, medium, high or max) ".to_owned()
    } else {
        format!(
            "Default effort [{}] (auto follows the task; or low, medium, high, max) ",
            iroute_app::classify::effort_name(current)
        )
    }
}

fn ask(prompt: &str) -> Result<String, Failure> {
    let mut output = io::stderr().lock();
    write!(output, "{prompt}")
        .and_then(|()| output.flush())
        .map_err(|_| Failure::new(8, "io_error", "Could not display setup."))?;
    let mut input = String::new();
    let count = io::stdin()
        .read_line(&mut input)
        .map_err(|_| Failure::new(8, "io_error", "Could not read the setup selection."))?;
    if count == 0 {
        return Err(declined());
    }
    Ok(input.trim().to_owned())
}

fn declined() -> Failure {
    Failure::new(4, "approval_declined", "Setup was cancelled.")
}

pub fn permissions(
    command: Permissions,
    paths: &ProjectPaths,
    load: impl Fn() -> Result<EffectiveConfig, Failure>,
) -> Result<Response, Failure> {
    match command {
        Permissions::Show => permission_summary(&load()?),
        Permissions::Set { key, value, scope } => {
            match key {
                PermissionKey::Approval => {
                    let setting: Approval =
                        serde_json::from_value(Value::String(value)).map_err(|_| {
                            Failure::invalid_arguments("Choose on-request, always, or never.")
                        })?;
                    settings::set_approval(paths, scope.into(), setting)?;
                }
                PermissionKey::Sandbox => {
                    let setting: Sandbox =
                        serde_json::from_value(Value::String(value)).map_err(|_| {
                            Failure::invalid_arguments(
                                "Choose read-only, workspace-write, or restricted-full-access.",
                            )
                        })?;
                    settings::set_sandbox(paths, scope.into(), setting)?;
                }
            }
            permission_summary(&load()?)
        }
        Permissions::Explain { tool_name } => {
            let (restriction, approvals, network) = match tool_name.as_str() {
                "source-summary" => (
                    "Reads a single allowed workspace file and produces a local report.",
                    false,
                    false,
                ),
                "cargo-test" => (
                    "Runs the fixed Cargo checks in an offline Docker snapshot.",
                    true,
                    false,
                ),
                "patch" | "apply" => (
                    "Shows the exact validated diff and requires approval before replacing source.",
                    true,
                    false,
                ),
                "remote-inference" => (
                    "Sends scoped context only with explicit --allow-remote and a permitting policy.",
                    true,
                    true,
                ),
                _ => {
                    return Err(Failure::invalid_arguments(
                        "Choose source-summary, cargo-test, patch, or remote-inference.",
                    ));
                }
            };
            let effective = load()?;
            let data = json!({"tool": tool_name, "restrictions": restriction, "requires_approval": approvals,
                "network": network, "effective": effective.config.security});
            let mut text = format!("{restriction}\n");
            let _ = write!(
                text,
                "Approval required  {approvals}\nNetwork required  {network}"
            );
            Ok(Response::new(data, text))
        }
    }
}

fn permission_summary(effective: &EffectiveConfig) -> Result<Response, Failure> {
    let security = &effective.config.security;
    let approval = json_value(security.approval)?;
    let sandbox = json_value(security.sandbox)?;
    let text = format!(
        "Approval  {}\nSandbox ceiling  {}\nTool network  {}\nAllowed paths  {}",
        approval.as_str().unwrap_or_default(),
        sandbox.as_str().unwrap_or_default(),
        security.allow_network_for_tools,
        terminal_text(&security.allowed_paths.join(", ")),
    );
    Ok(Response::new(
        json!({
            "effective": security,
            "profile": effective.config.execution.profile,
            "approval_sources": effective.explain("security.approval"),
            "sandbox_sources": effective.explain("security.sandbox"),
        }),
        text,
    ))
}

pub fn tasks(command: Tasks, paths: &ProjectPaths) -> Result<Response, Failure> {
    let (selected, task_id, graph) = match command {
        Tasks::List { run } => (run, None, None),
        Tasks::Show { task_id, run } => (run, Some(task_id), None),
        Tasks::Graph { run_id, format } => (run_id, None, Some(format)),
    };
    let Some(run) = history::tasks(paths, selected.as_deref())? else {
        if task_id.is_some() {
            return Err(missing_task());
        }
        return Ok(Response::new(
            json!({"run_id": null, "tasks": []}),
            "No runs in this project.",
        ));
    };
    if let Some(id) = task_id {
        let task = run
            .tasks
            .iter()
            .find(|task| task.plan.id == id)
            .ok_or_else(missing_task)?;
        let text = format!(
            "{}  {}\n{}\nDepends on  {}",
            task.plan.id,
            task.status,
            task.plan.title,
            task.plan.dependencies.join(", ")
        );
        return Ok(Response::new(
            json!({"run_id": run.run_id, "task": task}),
            terminal_text(&text),
        ));
    }
    let data = json_value(&run)?;
    let mut text = format!("Run {}  {}\n{}", run.run_id, run.status, run.goal);
    match graph {
        Some(GraphFormat::Json) => {
            text = serde_json::to_string_pretty(&data)
                .map_err(|_| Failure::internal("Could not render task graph."))?
        }
        Some(GraphFormat::Mermaid) => {
            text = "flowchart TD\n".into();
            for (index, task) in run.tasks.iter().enumerate() {
                let label = format!("{} ({})", task.plan.id, task.status)
                    .replace('&', "&amp;")
                    .replace('"', "&quot;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let _ = writeln!(
                    text,
                    "    t{index}[\"{}\"]",
                    terminal_text(&label).replace('\n', " ")
                );
                for dependency in &task.plan.dependencies {
                    if let Some(parent) = run
                        .tasks
                        .iter()
                        .position(|candidate| &candidate.plan.id == dependency)
                    {
                        let _ = writeln!(text, "    t{parent} --> t{index}");
                    }
                }
            }
        }
        format => {
            for task in &run.tasks {
                let _ = write!(
                    text,
                    "\n  {}  {}  {}",
                    task.plan.id, task.status, task.plan.title
                );
                if format.is_some() && !task.plan.dependencies.is_empty() {
                    let _ = write!(text, "  (depends on {})", task.plan.dependencies.join(", "));
                }
            }
        }
    }
    Ok(Response::new(data, terminal_text(&text)))
}

fn missing_task() -> Failure {
    Failure::new(
        2,
        "unknown_task",
        "No task with that ID exists in the selected project run.",
    )
}

#[cfg(test)]
mod tests {
    use iroute_core::Effort;

    use super::*;

    #[test]
    fn the_prompts_show_what_an_empty_answer_keeps() {
        assert_eq!(model_prompt("auto"), "Worker model [auto] ");
        assert_eq!(
            model_prompt("ollama/small:latest"),
            "Worker model [ollama/small:latest] (type auto to let iRoute choose) "
        );
        assert_eq!(
            model_prompt("ollama/sm\u{1b}[2Jall"),
            "Worker model [ollama/sm[2Jall] (type auto to let iRoute choose) "
        );
        assert_eq!(
            effort_prompt(Effort::Auto),
            "Default effort [auto] (auto, low, medium, high or max) "
        );
        assert_eq!(
            effort_prompt(Effort::Medium),
            "Default effort [medium] (auto follows the task; or low, medium, high, max) "
        );
    }
}
