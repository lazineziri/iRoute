use std::{
    io::{self, IsTerminal, Write},
    path::Path,
};

use iroute_app::{
    EffectiveConfig, ExecutionOverrides, ProjectPaths,
    execution::{
        self, RepositoryReviewRequest, RunRequest,
        sessions::{self, StartSession},
    },
};
use iroute_core::report::ReviewFocus;
use serde_json::json;

use crate::{
    Failure, Response,
    grammar::{
        GraphFormat, Models, Permissions, Sessions, Slots, Tasks, parse_effort, parse_profile,
        parse_reasoning,
    },
    history_commands, json_value,
    line_input::{LineInput, Typed},
    model_commands, patch_approval, patch_preview_response,
    progress::ProgressLine,
    render::{self, Style},
    resume_selection, setup_commands, styled_report, terminal_confirmation,
};

pub fn open(
    paths: &ProjectPaths,
    load: impl Fn(ExecutionOverrides) -> Result<EffectiveConfig, Failure>,
    non_interactive: bool,
    line: &ProgressLine,
    style: Style,
    start: StartSession<'_>,
) -> Result<Response, Failure> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    if non_interactive || !stdin.is_terminal() || !stdout.is_terminal() {
        return Err(Failure::invalid_arguments(
            "An interactive terminal is required. Run 'iroute help' for subcommands.",
        ));
    }
    let session = sessions::open(paths, start)?;
    let mut overrides = session
        .as_ref()
        .map(|record| record.overrides.clone())
        .unwrap_or_default();
    let mut config = load(overrides.clone())?;
    write_styled(&render::header(
        style,
        &paths.root.display().to_string(),
        config.config.execution.profile,
        config.config.execution.effort,
    ))?;
    if let Some(session) = &session {
        sessions::touch(paths, &session.id, &overrides)?;
        write_line(&format!("Session  {}", session.id))?;
    }
    let readiness = iroute_app::readiness::readiness(paths, &config.config, true)?;
    write_styled(&render::checklist(style, &readiness))?;
    write_styled(&render::slots(style, &readiness))?;
    if let Some(reason) = render::setup_offer(&readiness) {
        write_line(reason)?;
        if render::setup_helps(readiness.session_goal) && confirm_setup(&stdin)? {
            match setup_commands::setup(paths, || load(overrides.clone()), false, style) {
                Ok(response) => {
                    config = load(overrides.clone())?;
                    write_styled(&shown(&response))?;
                }
                Err(error) => report_failure(style, error),
            }
        }
    }
    write_line("Enter a goal or /help.")?;
    let mut input = LineInput::new(style)?;
    while let Typed::Line(entered) = input.read()? {
        let typed = entered.trim();
        if typed.is_empty() {
            continue;
        }
        let (command, argument) = split_command(typed);
        if matches!(command, "/exit" | "/quit") {
            break;
        }
        let previous = overrides.clone();
        let result = handle(
            Turn {
                paths,
                load: &load,
                line,
                style,
                command,
                argument,
            },
            &mut config,
            &mut overrides,
        );
        if let Some(session) = &session {
            if overrides != previous {
                sessions::touch(paths, &session.id, &overrides)?;
            }
            if matches!(command, "" | "/resume" | "/review" | "/apply") {
                let run_id = match &result {
                    Ok(response) => response.data["result"]["run_id"].as_str(),
                    Err(error) => error.run_id.as_deref(),
                };
                if let Some(run_id) = run_id {
                    sessions::link(paths, &session.id, run_id)?;
                }
            }
        }
        line.finish(result.is_ok());
        match result {
            Ok(response) => write_styled(&shown(&response))?,
            Err(error) => report_failure(style, error),
        }
    }
    Ok(Response::new(
        json!({"session": "closed", "session_id": session.map(|record| record.id)}),
        "Session closed.",
    ))
}

pub fn manage(
    command: Sessions,
    paths: &ProjectPaths,
    load: impl Fn(ExecutionOverrides) -> Result<EffectiveConfig, Failure>,
    non_interactive: bool,
    line: &ProgressLine,
    style: Style,
) -> Result<Response, Failure> {
    match command {
        Sessions::List => {
            let sessions = sessions::list(paths)?;
            let text = if sessions.is_empty() {
                "No saved sessions in this project.".into()
            } else {
                sessions
                    .iter()
                    .map(|session| {
                        format!(
                            "{}  {}  {} runs",
                            session.id,
                            session.updated_at,
                            session.runs.len()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(Response::new(
                json!({"sessions": sessions}),
                terminal_text(&text),
            ))
        }
        Sessions::Show { session_id } => {
            let session = sessions::show(paths, session_id.as_deref())?;
            let mut text = format!(
                "Session {}\nCreated  {}\nUpdated  {}",
                session.id, session.created_at, session.updated_at
            );
            for (setting, value) in session.overrides.as_object().into_iter().flatten() {
                text.push_str(&format!("\n  {setting}  {value}"));
            }
            for run in &session.runs {
                text.push_str(&format!("\n  {run}"));
            }
            Ok(Response::new(json_value(session)?, terminal_text(&text)))
        }
        Sessions::Resume { session_id } => open(
            paths,
            load,
            non_interactive,
            line,
            style,
            StartSession::Resume(session_id.as_deref()),
        ),
        Sessions::Delete {
            session_id,
            confirm,
        } => {
            sessions::show(paths, Some(&session_id))?;
            if !confirm {
                terminal_confirmation::require_terminal(
                    non_interactive,
                    "Use --confirm to authorize session deletion.",
                )?;
                if !terminal_confirmation::confirm(
                    &format!("Remove session {session_id} and its saved preferences."),
                    "Type 'delete' to confirm, or press Enter to cancel. ",
                    "delete",
                )? {
                    return Err(Failure::new(
                        4,
                        "approval_declined",
                        "Session deletion declined.",
                    ));
                }
            }
            sessions::delete(paths, &session_id)?;
            Ok(Response::new(
                json!({"session_id": session_id, "deleted": true}),
                "Session deleted. Project runs and reports are still available.",
            ))
        }
    }
}

fn split_command(line: &str) -> (&str, &str) {
    if !line.starts_with('/') {
        return ("", line);
    }
    line.split_once(char::is_whitespace)
        .map_or((line, ""), |(command, rest)| (command, rest.trim()))
}

struct SessionSettings<'a, F> {
    config: &'a mut EffectiveConfig,
    overrides: &'a mut ExecutionOverrides,
    load: &'a F,
}

/// What one line typed in the session needs besides the session's settings.
struct Turn<'a, L> {
    paths: &'a ProjectPaths,
    load: &'a L,
    line: &'a ProgressLine,
    style: Style,
    command: &'a str,
    argument: &'a str,
}

fn handle(
    turn: Turn<'_, impl Fn(ExecutionOverrides) -> Result<EffectiveConfig, Failure>>,
    config: &mut EffectiveConfig,
    overrides: &mut ExecutionOverrides,
) -> Result<Response, Failure> {
    let Turn {
        paths,
        load,
        line,
        style,
        command,
        argument,
    } = turn;
    let progress = &|message: &str| line.report(message);
    let route_shown = line.is_shown();
    match command {
        "/help" => Ok(Response::new(json!({}), render::help(Style::PLAIN))
            .styled(style, || render::help(style))),
        "/status" => history_commands::status(paths, config, style, true),
        "/setup" => {
            let response = setup_commands::setup(paths, || load(overrides.clone()), false, style)?;
            *config = load(overrides.clone())?;
            Ok(response)
        }
        "/report" => history_commands::report(paths, (!argument.is_empty()).then_some(argument)),
        "/tasks" => setup_commands::tasks(
            Tasks::List {
                run: (!argument.is_empty()).then(|| argument.to_owned()),
            },
            paths,
        ),
        "/graph" => setup_commands::tasks(
            Tasks::Graph {
                run_id: (!argument.is_empty()).then(|| argument.to_owned()),
                format: GraphFormat::Text,
            },
            paths,
        ),
        "/permissions" => {
            setup_commands::permissions(Permissions::Show, paths, || load(overrides.clone()))
        }
        "/models" => model_commands::models(
            Models::List {
                provider: None,
                capability: None,
            },
            paths,
            &config.config,
        ),
        "/slots" => model_commands::slots(Slots::List, paths, &config.config),
        "/profile" | "/effort" | "/reasoning" => update_setting(
            SessionSettings {
                config,
                overrides,
                load,
            },
            command,
            argument,
        ),
        "/plan" => {
            let plan = execution::plan(paths, &config.config, argument, None)?;
            Ok(Response::new(
                json_value(&plan)?,
                format!("Saved plan {} with {} tasks.", plan.id, plan.tasks.len()),
            ))
        }
        "/review" => {
            let result = execution::review_repository(
                paths,
                &config.config,
                RepositoryReviewRequest {
                    batched: false,
                    path: (!argument.is_empty()).then(|| Path::new(argument)),
                    focus: ReviewFocus::Quality,
                    output: None,
                    allow_remote: false,
                },
                progress,
            )?;
            styled_report(result, style, route_shown)
        }
        "/context" => crate::repository_preview_response(execution::preview_repository(
            paths,
            &config.config,
            (!argument.is_empty()).then(|| Path::new(argument)),
            ReviewFocus::Quality,
            false,
        )?),
        "/patch" => patch_preview_response(execution::preview_patch(
            paths,
            &config.config,
            (!argument.is_empty()).then_some(argument),
        )?),
        "/apply" => patch_approval::apply(
            paths,
            || load(overrides.clone()),
            (!argument.is_empty()).then_some(argument),
            None,
            false,
            progress,
        ),
        "/resume" => {
            let run_id = if argument.is_empty() {
                resume_selection::select(paths, false)?
            } else {
                argument.to_owned()
            };
            styled_report(
                execution::resume(paths, &config.config, &run_id, false, progress)?,
                style,
                route_shown,
            )
        }
        "" => styled_report(
            execution::run(
                paths,
                &config.config,
                RunRequest {
                    goal: argument,
                    input: None,
                    output: None,
                    budget_usd: None,
                    route: Default::default(),
                    source_summary: false,
                    verify_with: None,
                    reuse: false,
                    chatgpt_preview: None,
                    auto_route: true,
                },
                progress,
            )?,
            style,
            route_shown,
        ),
        _ => Err(Failure::invalid_arguments(
            "Unknown session command. Use /help.",
        )),
    }
}

fn update_setting(
    settings: SessionSettings<'_, impl Fn(ExecutionOverrides) -> Result<EffectiveConfig, Failure>>,
    command: &str,
    argument: &str,
) -> Result<Response, Failure> {
    if !argument.is_empty() {
        let mut next = settings.overrides.clone();
        match command {
            "/profile" => {
                next.profile = Some(parse_profile(argument).map_err(Failure::invalid_arguments)?)
            }
            "/effort" => {
                next.effort = Some(parse_effort(argument).map_err(Failure::invalid_arguments)?)
            }
            _ => {
                next.reasoning =
                    Some(parse_reasoning(argument).map_err(Failure::invalid_arguments)?)
            }
        }
        *settings.config = (settings.load)(next.clone())?;
        *settings.overrides = next;
    }
    let key = command.trim_start_matches('/');
    let dotted = format!("execution.{key}");
    let value = settings
        .config
        .get(&dotted)
        .ok_or_else(|| Failure::internal("Session setting unavailable."))?;
    Ok(Response::new(
        json!({"key": key, "value": json_value(value)?}),
        format!("Session {key} {value}"),
    ))
}

fn terminal_error(_: io::Error) -> Failure {
    Failure::new(8, "io_error", "Could not read or write the terminal.")
}

fn write_line(text: &str) -> Result<(), Failure> {
    writeln!(io::stdout().lock(), "{}", terminal_text(text)).map_err(terminal_error)
}

/// What the session prints for a result. Only a drawing made by the renderer
/// goes out as it is: its colour sequences are its own, and every name in it
/// was filtered when it was drawn. Any other text may name files, models or
/// goals, so it is filtered here.
fn shown(response: &Response) -> String {
    match &response.styled {
        Some(drawn) => drawn.clone(),
        None => terminal_text(&response.text),
    }
}

/// Writes text the renderer drew, or text that `shown` has filtered.
fn write_styled(text: &str) -> Result<(), Failure> {
    writeln!(io::stdout().lock(), "{}", text.trim_end()).map_err(terminal_error)
}

fn report_failure(style: Style, error: Failure) {
    eprintln!(
        "{}",
        render::failure(style, error.code, &error.message, goal_hint(error.code))
    );
    if let Some(run_id) = error.run_id {
        eprintln!("  Run {}", terminal_text(&run_id));
    }
}

/// The session command that helps with a failure, where there is one.
fn goal_hint(code: &str) -> Option<&'static str> {
    (code == "provider_unavailable").then_some("/setup")
}

/// Asks whether to run the guided setup now. An empty answer means yes.
fn confirm_setup(stdin: &io::Stdin) -> Result<bool, Failure> {
    write!(io::stdout(), "Set it up now? [Y/n] ")
        .and_then(|()| io::stdout().flush())
        .map_err(terminal_error)?;
    let mut answer = String::new();
    stdin.read_line(&mut answer).map_err(terminal_error)?;
    Ok(matches!(
        answer.trim().to_lowercase().as_str(),
        "" | "y" | "yes"
    ))
}

pub(crate) use crate::render::terminal_text;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_without_a_terminal_drawing_is_filtered_before_it_is_shown() {
        let hostile = "src/ev\u{1b}[2Jil.rs\u{202e}\nnext line";
        let plain = Response::new(json!({}), hostile);
        assert_eq!(shown(&plain), "src/ev[2Jil.rs\nnext line");

        let colour = Style {
            color: true,
            unicode: true,
        };
        let drawn = Response::new(json!({}), hostile).styled(colour, || render::help(colour));
        assert_eq!(shown(&drawn), render::help(colour));
        assert!(shown(&drawn).contains('\u{1b}'));
    }

    #[test]
    fn a_missing_provider_points_at_setup_and_other_failures_do_not() {
        assert_eq!(goal_hint("provider_unavailable"), Some("/setup"));
        assert_eq!(goal_hint("incomplete_report"), None);
        assert_eq!(goal_hint("budget_exceeded"), None);
    }

    #[test]
    fn command_parser_keeps_the_whole_path_or_goal() {
        assert_eq!(
            split_command("/review src/my folder"),
            ("/review", "src/my folder")
        );
        assert_eq!(split_command("Write a report"), ("", "Write a report"));
        assert_eq!(split_command("/resume"), ("/resume", ""));
        assert_eq!(
            terminal_text("Hello\u{001b}\u{202e}\nWorld"),
            "Hello\nWorld"
        );
    }
}
