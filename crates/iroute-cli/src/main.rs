mod benchmark_commands;
mod cache_commands;
mod chatgpt_auth;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod coding_commands;
mod grammar;
mod history_commands;
mod line_input;
mod model_commands;
mod patch_approval;
mod progress;
mod render;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
mod repository_commands;
mod resume_selection;
mod sandbox_commands;
mod setup_commands;
mod terminal_confirmation;
mod terminal_session;

use std::{
    env,
    ffi::OsString,
    fmt::Write as _,
    io::{self, IsTerminal, Write},
    path::Path,
    process::ExitCode,
};

use clap::{CommandFactory, Parser, error::ErrorKind};
use grammar::{
    Cli, Command, Config, Reports, RunTool, Tools, parse_effort, parse_profile, parse_reasoning,
};
use iroute_app::execution::{
    self, PatchPreview, RepositoryReviewRequest, RunCandidate, RunError, RunOutcome, RunRequest,
};
use iroute_app::routing::RouteOptions;
use iroute_app::{AppError, ConfigOverrides, EffectiveConfig, ExecutionOverrides, ProjectPaths};
use iroute_core::{PolicyCeiling, report::RepositoryPreview};
use serde::Serialize;
use serde_json::{Value, json};

const OUTPUT_SCHEMA_VERSION: u8 = 1;

struct Response {
    data: Value,
    text: String,
    /// The same result drawn for a terminal. Absent when the output is plain.
    styled: Option<String>,
}

impl Response {
    fn new(data: Value, text: impl Into<String>) -> Self {
        Self {
            data,
            text: text.into(),
            styled: None,
        }
    }

    /// Adds the terminal drawing of this result, unless the style is plain.
    fn styled(mut self, style: render::Style, draw: impl FnOnce() -> String) -> Self {
        if style != render::Style::PLAIN {
            self.styled = Some(draw());
        }
        self
    }

    /// What to print. A drawing made by the renderer goes out as it is: its
    /// colour sequences are its own, and every name in it was filtered when
    /// it was drawn. Any other text may name files, models or goals, so on a
    /// terminal it is filtered. A pipe or a file gets it as it is.
    fn printed(&self, terminal: bool) -> String {
        match &self.styled {
            Some(drawn) => drawn.clone(),
            None if terminal => render::terminal_text(&self.text),
            None => self.text.clone(),
        }
    }
}

struct Failure {
    exit: u8,
    code: &'static str,
    message: String,
    run_id: Option<String>,
    candidates: Vec<RunCandidate>,
}

impl Failure {
    fn new(exit: u8, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            exit,
            code,
            message: message.into(),
            run_id: None,
            candidates: Vec::new(),
        }
    }

    fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(2, "invalid_arguments", message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(8, "internal_error", message)
    }
}

impl From<AppError> for Failure {
    fn from(error: AppError) -> Self {
        match error {
            AppError::InvalidConfig(message) => Self::new(2, "invalid_config", message),
            AppError::Io(message) => Self::new(8, "io_error", message),
            AppError::Internal(message) => Self::internal(message),
        }
    }
}

impl From<RunError> for Failure {
    fn from(error: RunError) -> Self {
        Self {
            exit: error.exit,
            code: error.code,
            message: error.message.to_owned(),
            run_id: error.run_id,
            candidates: Vec::new(),
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().collect();
    let requested_json = args
        .iter()
        .skip(1)
        .take_while(|arg| arg.as_os_str() != "--")
        .any(|arg| arg == "--json");

    let outcome = match Cli::try_parse_from(args) {
        Ok(cli) => execute(cli),
        Err(error) => match error.kind() {
            ErrorKind::DisplayHelp => {
                let text = error.to_string();
                Ok(Response::new(json!({ "help": &text }), text))
            }
            ErrorKind::DisplayVersion => Ok(version()),
            kind => Err(parse_failure(kind)),
        },
    };

    match outcome {
        Ok(response) => {
            let output = if requested_json {
                let json = json!({
                    "schema_version": OUTPUT_SCHEMA_VERSION,
                    "status": "ok",
                    "data": response.data,
                });
                writeln!(io::stdout().lock(), "{json}")
            } else {
                let terminal = io::stdout().is_terminal();
                writeln!(
                    io::stdout().lock(),
                    "{}",
                    response.printed(terminal).trim_end()
                )
            };
            if let Err(error) = output {
                eprintln!("iroute: Could not write result: {error}");
                return ExitCode::from(8);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("iroute: {}", error.message);
            if let Some(run_id) = &error.run_id {
                eprintln!("iroute: Run {run_id}");
            }
            if !requested_json {
                for candidate in &error.candidates {
                    eprintln!(
                        "  {}  {}  {}",
                        candidate.run_id, candidate.started_at, candidate.goal
                    );
                }
            }
            if requested_json {
                let mut response = json!({
                    "schema_version": OUTPUT_SCHEMA_VERSION,
                    "status": "error",
                    "error": { "code": error.code, "message": error.message },
                });
                if let Some(run_id) = error.run_id {
                    response["error"]["run_id"] = json!(run_id);
                }
                if !error.candidates.is_empty() {
                    response["error"]["candidates"] = json!(error.candidates);
                }
                let _ = writeln!(io::stdout().lock(), "{response}");
            }
            ExitCode::from(error.exit)
        }
    }
}

fn parse_failure(kind: ErrorKind) -> Failure {
    let message = match kind {
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => {
            "Unknown argument or command. Run 'iroute help' for usage."
        }
        ErrorKind::MissingRequiredArgument | ErrorKind::MissingSubcommand => {
            "A required argument or subcommand is missing. Use --help on the command for usage."
        }
        ErrorKind::ArgumentConflict => {
            "Conflicting arguments. Use --help on the command for usage."
        }
        _ => "Invalid argument value or flag. Use --help on the command for accepted values.",
    };
    let usage = Cli::command().render_usage();
    Failure::invalid_arguments(format!("{message}\n{usage}"))
}

fn execute(cli: Cli) -> Result<Response, Failure> {
    let term = env::var("TERM").ok();
    let error_terminal = io::stderr().is_terminal();
    let line = progress::ProgressLine::new(
        progress::liveness(cli.quiet, error_terminal, term.as_deref()),
        render::Style::detect(error_terminal, cli.no_color, |name| env::var(name).ok()),
        cli.verbose,
    );
    let result = dispatch(cli, &line);
    line.finish(result.is_ok());
    result
}

fn dispatch(cli: Cli, line: &progress::ProgressLine) -> Result<Response, Failure> {
    let paths = || project_paths(cli.project.as_deref());
    let session_config = |paths: &ProjectPaths, session: ExecutionOverrides| {
        let overrides = ConfigOverrides {
            environment: ExecutionOverrides {
                profile: read_override("IROUTE_PROFILE", parse_profile)?,
                effort: read_override("IROUTE_EFFORT", parse_effort)?,
                reasoning: read_override("IROUTE_REASONING", parse_reasoning)?,
            },
            cli: ExecutionOverrides {
                profile: cli.profile,
                effort: cli.effort,
                reasoning: cli.reasoning.clone(),
            },
            session,
            ..ConfigOverrides::default()
        };
        EffectiveConfig::load(paths, overrides, &PolicyCeiling::default()).map_err(Failure::from)
    };
    let config = |paths: &ProjectPaths| session_config(paths, ExecutionOverrides::default());
    let style = render::Style::detect(io::stdout().is_terminal(), cli.no_color, |name| {
        env::var(name).ok()
    });
    // The progress line filters what it shows: the text can carry provider
    // and model names.
    let progress = |message: &str| line.report(message);

    match cli.command {
        #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
        Some(Command::Code {
            command: Some(command),
            ..
        }) => {
            let paths = paths()?;
            coding_commands::handle(
                command,
                &paths,
                || config(&paths),
                cli.non_interactive || cli.json,
                progress,
            )
        }
        #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
        Some(Command::Code {
            command: None,
            goal,
        }) => {
            let paths = paths()?;
            coding_commands::goal(&paths, &config(&paths)?.config, goal, progress)
        }
        #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
        Some(Command::Impact {
            target,
            direction,
            depth,
            language_server,
        }) => {
            let paths = paths()?;
            repository_commands::impact(
                &paths,
                &config(&paths)?.config,
                &target,
                direction,
                depth,
                language_server.as_deref(),
            )
        }
        #[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
        Some(Command::Repo(repo)) => {
            let paths = paths()?;
            repository_commands::handle(repo.command, &paths, &config(&paths)?.config)
        }
        Some(Command::Version) => Ok(version()),
        Some(Command::Help { command }) => help(&command),
        Some(Command::Init { force }) => {
            let result = iroute_app::init(&paths()?, force)?;
            let ignore_note = if result.gitignore_updated {
                "\nUpdated the workspace .gitignore."
            } else {
                ""
            };
            Ok(Response::new(
                json_value(&result)?,
                format!(
                    "Project configuration {} at {}.{ignore_note}",
                    result.config,
                    result.config_path.display(),
                ),
            ))
        }
        Some(Command::Doctor | Command::Setup { check: true }) => {
            let paths = paths()?;
            diagnostics(&paths, &config(&paths)?, cli.verbose, style, false)
        }
        Some(Command::Plan {
            goal,
            output,
            patch,
        }) => {
            let paths = paths()?;
            let effective = config(&paths)?;
            if let Some(patch) = patch {
                let plan = execution::plan_patch(
                    &paths,
                    &effective.config,
                    &goal,
                    &patch,
                    output.as_deref(),
                )?;
                return Ok(Response::new(
                    json_value(&plan)?,
                    format!(
                        "Saved patch plan {}. Run 'iroute apply --preview' to inspect it.",
                        plan.id
                    ),
                ));
            }
            let plan = execution::plan(&paths, &effective.config, &goal, output.as_deref())?;
            Ok(Response::new(
                json_value(&plan)?,
                format!("Saved plan {} with {} tasks.", plan.id, plan.tasks.len()),
            ))
        }
        Some(Command::Apply {
            plan_id,
            preview: true,
            ..
        }) => {
            let paths = paths()?;
            patch_preview_response(execution::preview_patch(
                &paths,
                &config(&paths)?.config,
                plan_id.as_deref(),
            )?)
        }
        Some(Command::Apply {
            plan_id, approval, ..
        }) => {
            let paths = paths()?;
            patch_approval::apply(
                &paths,
                || config(&paths),
                plan_id.as_deref(),
                approval.map(Into::into),
                cli.non_interactive || cli.json,
                progress,
            )
        }
        Some(Command::Run {
            goal,
            input,
            output,
            budget_usd,
            slot,
            verify_with,
            allow_remote,
            chatgpt_preview,
            chatgpt_model,
            approval,
            tool,
            image,
            reuse,
        }) => {
            let paths = paths()?;
            if matches!(tool, Some(RunTool::CargoTest)) {
                if input.is_some() || output.is_some() || budget_usd.is_some() {
                    return Err(Failure::invalid_arguments(
                        "Cargo test uses the detected project, a private receipt, and zero model calls. Use --project to select another root.",
                    ));
                }
                return sandbox_commands::run(
                    &paths,
                    || config(&paths),
                    &goal,
                    image.as_deref(),
                    approval.map(Into::into),
                    cli.non_interactive || cli.json,
                    progress,
                );
            }
            if image.is_some() {
                return Err(Failure::invalid_arguments(
                    "--image requires --tool cargo-test.",
                ));
            }
            let auto_route = slot.is_none();
            let result = execution::run(
                &paths,
                &config(&paths)?.config,
                RunRequest {
                    auto_route,
                    goal: &goal,
                    input: input.as_deref(),
                    output: output.as_deref(),
                    budget_usd,
                    route: RouteOptions {
                        position: slot.map(Into::into).unwrap_or_default(),
                        allow_remote,
                        approval: approval.map(Into::into),
                    },
                    source_summary: tool.is_some(),
                    verify_with: verify_with.map(Into::into),
                    reuse,
                    chatgpt_preview: chatgpt_preview.map(|account| execution::ChatGptPreview {
                        account,
                        model: chatgpt_model,
                    }),
                },
                progress,
            )?;
            styled_report(result, style, line.take_route_shown())
        }
        Some(Command::Resume {
            run_id,
            allow_remote,
        }) => {
            let paths = paths()?;
            let run_id = match run_id {
                Some(run_id) => run_id,
                None => resume_selection::select(&paths, cli.json || cli.non_interactive)?,
            };
            let result = execution::resume(
                &paths,
                &config(&paths)?.config,
                &run_id,
                allow_remote,
                progress,
            )?;
            styled_report(result, style, line.take_route_shown())
        }
        Some(Command::Review {
            path,
            focus,
            batched,
            allow_remote,
            output,
            preview,
        }) => {
            let paths = paths()?;
            let effective = config(&paths)?;
            let focus = focus.into();
            if preview {
                return repository_preview_response(execution::preview_repository(
                    &paths,
                    &effective.config,
                    path.as_deref(),
                    focus,
                    batched,
                )?);
            }
            let result = execution::review_repository(
                &paths,
                &effective.config,
                RepositoryReviewRequest {
                    path: path.as_deref(),
                    focus,
                    batched,
                    allow_remote,
                    output: output.as_deref(),
                },
                progress,
            )?;
            styled_report(result, style, line.take_route_shown())
        }
        Some(Command::Auth(command)) => {
            let paths = paths()?;
            model_commands::auth(
                command,
                &paths,
                &config(&paths)?.config,
                cli.non_interactive || cli.json,
            )
        }
        Some(Command::Providers(command)) => {
            let paths = paths()?;
            model_commands::providers(command, &paths, &config(&paths)?.config)
        }
        Some(Command::Models(command)) => {
            let paths = paths()?;
            model_commands::models(command, &paths, &config(&paths)?.config)
        }
        Some(Command::Slots(command)) => {
            let paths = paths()?;
            model_commands::slots(command, &paths, &config(&paths)?.config)
        }
        Some(Command::Profiles(command)) => {
            let paths = paths()?;
            model_commands::profiles(command, &paths, &config(&paths)?.config)
        }
        Some(Command::Effort(command)) => {
            let paths = paths()?;
            model_commands::effort(command, &paths, &config(&paths)?.config)
        }
        Some(Command::Tools(Tools::Test { tool_id, image, .. })) if tool_id == "cargo-test" => {
            let paths = paths()?;
            sandbox_commands::preview(&paths, &config(&paths)?.config, image.as_deref())
        }
        Some(Command::Tools(command)) => model_commands::tools(command),
        Some(Command::Cache(command)) => {
            let paths = paths()?;
            cache_commands::handle(
                command,
                &paths,
                &config(&paths)?.config,
                cli.non_interactive || cli.json,
            )
        }
        Some(Command::Benchmark(command)) => {
            let paths = paths()?;
            benchmark_commands::handle(command, &paths, || config(&paths), progress)
        }
        Some(Command::Status) => {
            let paths = paths()?;
            history_commands::status(&paths, &config(&paths)?, style, false)
        }
        Some(Command::Reports(Reports::Show(selection))) => {
            history_commands::report(&paths()?, selection.run.as_deref())
        }
        Some(Command::Config(Config::Path)) => {
            let paths = paths()?;
            let files = paths.config_files()?;
            let mut text = format!("Project root  {}", paths.root.display());
            for file in &files {
                let path = file
                    .path
                    .as_deref()
                    .map_or_else(|| "unavailable".into(), Path::to_string_lossy);
                let status = if file.exists { "exists" } else { "absent" };
                text.push_str(&format!("\n{:<13} {path} ({status})", file.scope));
            }
            Ok(Response::new(
                json!({ "project": json_value(paths.root)?, "files": json_value(files)? }),
                text,
            ))
        }
        Some(Command::Config(
            command @ (Config::Show { .. }
            | Config::Get { .. }
            | Config::Validate
            | Config::Explain { .. }),
        )) => inspect_config(command, config(&paths()?)?),
        Some(Command::Modules(_)) => Err(Failure::new(
            8,
            "feature_disabled",
            "This optional integration is disabled in this build.",
        )),
        Some(Command::Setup { check: false }) => {
            let paths = paths()?;
            setup_commands::setup(
                &paths,
                || config(&paths),
                cli.non_interactive || cli.json,
                style,
            )
        }
        Some(Command::Tasks(command)) => setup_commands::tasks(command, &paths()?),
        Some(Command::Sessions(command)) => {
            let paths = paths()?;
            terminal_session::manage(
                command,
                &paths,
                |session| session_config(&paths, session),
                cli.non_interactive || cli.json,
                line,
                style,
            )
        }
        Some(Command::Permissions(command)) => {
            let paths = paths()?;
            setup_commands::permissions(command, &paths, || config(&paths))
        }
        None => {
            let paths = paths()?;
            terminal_session::open(
                &paths,
                |session| session_config(&paths, session),
                cli.non_interactive || cli.json,
                line,
                style,
                execution::sessions::StartSession::New,
            )
        }
        _ => Err(Failure::new(
            8,
            "not_implemented",
            "This command is planned for a later milestone.",
        )),
    }
}

/// A run's result, with the terminal drawing of it for a styled terminal.
/// `route_shown` says that progress already showed the task and the route.
fn styled_report(
    result: RunOutcome,
    style: render::Style,
    route_shown: bool,
) -> Result<Response, Failure> {
    let drawn = (style != render::Style::PLAIN).then(|| {
        let mut drawn = String::new();
        let route = result
            .task_route
            .as_ref()
            .and_then(|route| render::result_route(style, route, same_model(&result), route_shown));
        if let Some(route) = route {
            drawn.push_str(&route);
            drawn.push('\n');
        }
        let usage = &result.result.usage;
        let tokens = match (usage.input_tokens, usage.output_tokens) {
            (None, None) => None,
            (input, output) => Some(input.unwrap_or(0) + output.unwrap_or(0)),
        };
        drawn.push_str(&render::outcome(
            style,
            "report saved",
            tokens,
            &env::current_dir().map_or_else(
                |_| result.artifact_path.display().to_string(),
                |folder| render::relative(&result.artifact_path, &folder),
            ),
        ));
        if let Some(cache) = &result.result.cache {
            drawn.push_str(&format!(
                "\nReused report from {} with zero inference calls.",
                render::terminal_text(&cache.origin_run_id)
            ));
        }
        if let Some(path) = &result.export_path {
            drawn.push_str(&format!(
                "\nExported to {}",
                render::terminal_text(&path.display().to_string())
            ));
        }
        drawn
    });
    let mut response = report_response(result)?;
    response.styled = drawn;
    Ok(response)
}

/// Whether the check was done by the model that wrote the draft.
fn same_model(result: &RunOutcome) -> bool {
    let drafted = &result.result.executor;
    result.review.as_ref().is_some_and(|review| {
        review.executor.provider == drafted.provider
            && iroute_app::routing::same_model(&review.executor.model, &drafted.model)
    })
}

fn report_response(result: RunOutcome) -> Result<Response, Failure> {
    let mut text = String::new();
    if let Some(route) = &result.task_route {
        text.push_str(&render::route_lines(
            render::Style::PLAIN,
            route,
            same_model(&result),
        ));
        text.push('\n');
    }
    text.push_str(&format!(
        "Verified report for {}\n{}",
        result.result.run_id,
        result.artifact_path.display()
    ));
    if let Some(cache) = &result.result.cache {
        text.push_str(&format!(
            "\nReused report from {} with zero inference calls.",
            cache.origin_run_id
        ));
    }
    if let Some(path) = &result.export_path {
        text.push_str(&format!("\nExported to {}", path.display()));
    }
    Ok(Response::new(json_value(result)?, text))
}

fn repository_preview_response(preview: RepositoryPreview) -> Result<Response, Failure> {
    let mut text = format!(
        "Selected {} of {} tracked files ({} excerpted)",
        preview.selected_files, preview.tracked_files, preview.excerpted_files,
    );
    if let (Some(ranges), Some(batches)) = (preview.source_ranges, preview.batches) {
        write!(text, "\n{ranges} source ranges in {batches} batches").ok();
    }
    for file in &preview.files {
        text.push_str(&format!("\n  {}  {}", file.sha256, file.path));
    }
    Ok(Response::new(json_value(preview)?, text))
}

fn patch_preview_response(preview: PatchPreview) -> Result<Response, Failure> {
    let text = patch_preview_text(&preview);
    Ok(Response::new(json_value(preview)?, text))
}

fn patch_preview_text(preview: &PatchPreview) -> String {
    let mut text = format!(
        "Patch preview {}\nManifest SHA-256 {}\n",
        preview.plan_id, preview.source_digest
    );
    for file in &preview.files {
        let _ = writeln!(
            text,
            "{}\n  Before {}\n  After  {}",
            file.path, file.before_sha256, file.after_sha256
        );
    }
    text.push('\n');
    text.push_str(&preview.diff);
    text
}

fn project_paths(project: Option<&Path>) -> Result<ProjectPaths, Failure> {
    let cwd = env::current_dir().map_err(|error| {
        Failure::new(
            8,
            "io_error",
            format!("Cannot find current directory: {error}"),
        )
    })?;
    Ok(ProjectPaths::discover(project, &cwd)?)
}

fn read_override<T>(
    name: &'static str,
    parse: impl FnOnce(&str) -> Result<T, &'static str>,
) -> Result<Option<T>, Failure> {
    match env::var(name) {
        Ok(value) => parse(&value)
            .map(Some)
            .map_err(|message| Failure::new(2, "invalid_config", format!("{name}: {message}"))),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(Failure::new(
            2,
            "invalid_config",
            format!("{name} must be valid Unicode"),
        )),
    }
}

fn version() -> Response {
    let version = env!("CARGO_PKG_VERSION");
    let platform = env::consts::OS;
    let arch = env::consts::ARCH;
    Response::new(
        json!({ "version": version, "os": platform, "arch": arch }),
        format!("iroute {version} ({platform}/{arch})"),
    )
}

fn help(path: &[String]) -> Result<Response, Failure> {
    let mut root = Cli::command();
    root.build();
    let mut command = &mut root;
    for name in path {
        command = command
            .find_subcommand_mut(name)
            .ok_or_else(|| parse_failure(ErrorKind::InvalidSubcommand))?;
    }
    let text = command.render_long_help().to_string();
    Ok(Response::new(json!({ "help": &text }), text))
}

/// The read-only diagnostics, ending with the setup checklist and slots.
/// `probe` asks local providers for their models, which only the session
/// does; the standalone commands contact nothing.
fn diagnostics(
    paths: &ProjectPaths,
    effective: &EffectiveConfig,
    verbose: bool,
    style: render::Style,
    probe: bool,
) -> Result<Response, Failure> {
    let readiness = iroute_app::readiness::readiness(paths, &effective.config, probe)?;
    let checklist = |style| {
        format!(
            "\n{}\n{}",
            render::checklist(style, &readiness),
            render::slots(style, &readiness)
        )
    };
    let files = paths.config_files()?;
    let initialized = files[1].exists;
    let provider_count = effective.config.providers.len();
    let provider_status = if provider_count == 0 {
        "not_configured"
    } else {
        "configured_unchecked"
    };
    let credential_store = if iroute_app::credentials::supported() {
        "OS credential store supported"
    } else {
        "OS credential store unavailable"
    };
    let mut text = format!(
        "Project  {}\nConfiguration valid\nProviders  {provider_status} ({provider_count} configured)\n{credential_store}\nTool sandbox readiness unchecked.",
        paths.root.display(),
    );
    if verbose {
        for file in &files {
            if let Some(path) = &file.path {
                text.push_str(&format!("\n{}  {}", file.scope, path.display()));
            }
        }
    }
    // The text names the project folder and its configuration files, and a
    // path may hold control characters. Both forms below are built from the
    // filtered text.
    let text = render::terminal_text(&text);
    Ok(Response::new(
        json!({
            "project": json_value(&paths.root)?,
            "initialized": initialized,
            "configuration": { "valid": true, "files": json_value(files)? },
            "providers": { "status": provider_status, "configured": provider_count },
            "readiness": json_value(&readiness)?,
            "capabilities": { "provider_calls": true, "credential_store": iroute_app::credentials::supported(), "tool_sandbox": false, "tool_sandbox_status": "unchecked" }
        }),
        format!("{text}{}", checklist(render::Style::PLAIN)),
    )
    .styled(style, || format!("{text}{}", checklist(style))))
}

fn inspect_config(command: Config, effective: EffectiveConfig) -> Result<Response, Failure> {
    match command {
        Config::Show { .. } => {
            let text = toml::to_string_pretty(effective.values())
                .map_err(|_| Failure::internal("Could not render configuration"))?;
            Ok(Response::new(
                json!({ "config": json_value(effective.values())? }),
                text,
            ))
        }
        Config::Get { key, .. } => {
            let value = effective.get(&key).ok_or_else(missing_key)?;
            Ok(Response::new(
                json!({ "key": key, "value": json_value(value)? }),
                value.to_string(),
            ))
        }
        Config::Validate => Ok(Response::new(
            json!({ "valid": true }),
            "Configuration valid.",
        )),
        Config::Explain { key } => {
            let changes = effective.explain(&key).ok_or_else(missing_key)?;
            let mut text = key.clone();
            for change in changes {
                let origin = json_value(&change.origin)?;
                let scope = origin["scope"].as_str().unwrap_or_default();
                if let Some(path) = origin["path"].as_str() {
                    text.push_str(&format!("\n  {scope} ({path})  {}", change.value));
                } else {
                    text.push_str(&format!("\n  {scope}  {}", change.value));
                }
            }
            let mut data = json!({
                "key": key,
                "value": json_value(effective.get(&key))?,
                "history": json_value(changes)?,
            });
            if key.starts_with("slots.") && key.ends_with(".model") {
                data["model_availability"] = json!("unchecked");
                text.push_str("\n  Model availability  unchecked");
            }
            Ok(Response::new(data, text))
        }
        _ => Err(Failure::internal("Unexpected configuration command")),
    }
}

fn missing_key() -> Failure {
    Failure::new(
        2,
        "unknown_config_key",
        "No configuration value found for that key.",
    )
}

fn json_value(value: impl Serialize) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(|_| Failure::internal("Could not serialize result"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_the_renderer_did_not_draw_is_filtered_on_a_terminal() {
        let hostile = "src/ev\u{1b}[2Jil.rs\u{202e}\nnext line";
        let response = Response::new(json!({}), hostile);
        assert_eq!(response.printed(true), "src/ev[2Jil.rs\nnext line");
        // A pipe or a file gets the text as it is.
        assert_eq!(response.printed(false), hostile);

        let colour = render::Style {
            color: true,
            unicode: true,
        };
        let drawn = Response::new(json!({}), hostile).styled(colour, || render::help(colour));
        assert_eq!(drawn.printed(true), render::help(colour));
    }
}
