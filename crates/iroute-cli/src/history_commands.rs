use std::fmt::Write;

use iroute_app::{EffectiveConfig, ProjectPaths, execution::history};
use serde_json::json;

use crate::{
    Failure, Response, diagnostics, json_value, render::Style, terminal_session::terminal_text,
};

pub fn status(
    paths: &ProjectPaths,
    effective: &EffectiveConfig,
    style: Style,
    probe: bool,
) -> Result<Response, Failure> {
    let history = history::status(paths)?;
    let mut response = diagnostics(paths, effective, false, style, probe)?;
    let config = &effective.config;
    response.data["execution"] = json_value(&config.execution)?;
    response.data["budget"] = json_value(&config.budget)?;
    response.data["slots"] = json_value(&config.slots)?;
    response.data["policy"] = json!({
        "approval": config.security.approval,
        "sandbox": config.security.sandbox,
    });
    response.data["history"] = json_value(&history)?;
    let mut history_text = String::new();
    let text = &mut history_text;
    let _ = write!(
        text,
        "\n\nActive runs  {}\nInterrupted runs  {}",
        history.active_runs.len(),
        history.interrupted_runs.len(),
    );
    for (label, candidates) in [
        ("Active", &history.active_runs),
        ("Interrupted", &history.interrupted_runs),
    ] {
        for run in candidates {
            let _ = write!(
                text,
                "\n  {label}  {}  {}  {}",
                run.started_at,
                run.goal.escape_debug(),
                run.run_id
            );
        }
    }
    if !history.recent_runs.is_empty() {
        let _ = write!(text, "\n\nRecent runs ({} days)", history.recent_days);
        for run in history.recent_runs {
            let _ = write!(
                text,
                "\n  {}  {}  {}",
                run.finished_at,
                run.status,
                run.goal.escape_debug()
            );
        }
    }
    let _ = write!(
        text,
        "\nOlder runs  {} completed, {} failed",
        history.older_runs.completed, history.older_runs.failed,
    );
    if let Some(report) = history.latest_report {
        let _ = write!(
            text,
            "\n\nLatest report  {}  {}\nRead with iroute reports show",
            report.finished_at,
            report.goal.escape_debug(),
        );
    } else {
        text.push_str("\n\nNo completed reports yet.");
    }
    // The history names goals and reports, so it is filtered. The styled
    // diagnostics above it carry colour sequences and are already filtered.
    let history_text = terminal_text(&history_text);
    response.text = terminal_text(&response.text) + &history_text;
    if let Some(styled) = &mut response.styled {
        styled.push_str(&history_text);
    }
    Ok(response)
}

pub fn report(paths: &ProjectPaths, run_id: Option<&str>) -> Result<Response, Failure> {
    let report = history::report(paths, run_id)?;
    let text = terminal_text(&report.content);
    Ok(Response::new(json_value(report)?, text))
}
