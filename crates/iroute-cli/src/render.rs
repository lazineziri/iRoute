//! Draws the pieces of iRoute's terminal output.
//!
//! Everything here returns a string for a given `Style`, so each piece can be
//! compared with a literal in tests and the callers never deal with escape
//! sequences. Text that comes from configuration, a provider, or a model is
//! filtered before it is styled.
//!
//! State is never carried by colour or by a symbol alone: every mark has a
//! word beside it, and without Unicode the marks are ASCII.

use std::path::Path;

use anstyle::{AnsiColor, Style as Ansi};
use iroute_app::{
    classify::effort_name,
    execution::TaskRouteRecord,
    readiness::{ProviderState, Readiness, SessionGoal, Warning},
};
use iroute_core::{Effort, Position, Profile};

const HELP: &str = "Type a goal to run a report.\n\
/review [path]   Review Git-tracked source\n\
/context [path]  Preview selected Git-tracked source\n\
/plan <goal>     Save an execution plan\n\
/patch [plan-id] Preview a saved patch plan\n\
/apply [plan-id] Review and approve a saved patch\n\
/resume [id]     Resume work in this folder\n\
/status          Show project status and run history\n\
/report [id]     Read the latest report in this folder\n\
/tasks [run]     List journaled run tasks\n\
/graph [run]     Show task dependencies\n\
/permissions     Show the effective restrictions\n\
/models          List discovered models\n\
/slots           Show effective model positions\n\
/profile [name]  Show or set the session profile\n\
/effort [level]  Show or set the session effort\n\
/reasoning [id]  Show or set the session reasoning request\n\
/setup           Set up a provider and models\n\
/help            Show these commands\n\
/exit            Close the session";

/// Removes what must never reach a terminal from text iRoute did not write:
/// control characters, which include escape sequences, and the characters
/// that reorder text.
pub(crate) fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|character| {
            (!character.is_control() || matches!(character, '\n' | '\t'))
                && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// How much the output may assume about the terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Style {
    pub color: bool,
    pub unicode: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Role {
    Success,
    Warning,
    Failure,
    Accent,
    Dim,
    Strong,
}

impl Style {
    /// For pipes, files and tests: no colour and nothing outside ASCII.
    pub const PLAIN: Self = Self {
        color: false,
        unicode: false,
    };

    /// Away from a terminal the output is always plain. On one, colour
    /// follows `--no-color`, `NO_COLOR` and `TERM=dumb`, and symbols follow
    /// the locale.
    pub fn detect(
        is_terminal: bool,
        no_color_flag: bool,
        env: impl Fn(&str) -> Option<String>,
    ) -> Self {
        if !is_terminal {
            return Self::PLAIN;
        }
        let set = |name: &str| env(name).filter(|value| !value.is_empty());
        let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .find_map(set)
            .is_some_and(|locale| {
                let locale = locale.to_lowercase();
                locale.contains("utf-8") || locale.contains("utf8")
            });
        Self {
            color: !no_color_flag
                && set("NO_COLOR").is_none()
                && env("TERM").as_deref() != Some("dumb"),
            unicode: utf8,
        }
    }

    pub(crate) fn paint(self, role: Role, text: &str) -> String {
        if !self.color {
            return text.to_owned();
        }
        let ansi = match role {
            Role::Success => Ansi::new().fg_color(Some(AnsiColor::Green.into())),
            Role::Warning => Ansi::new().fg_color(Some(AnsiColor::Yellow.into())),
            Role::Failure => Ansi::new().fg_color(Some(AnsiColor::Red.into())),
            Role::Accent => Ansi::new().fg_color(Some(AnsiColor::Cyan.into())),
            Role::Dim => Ansi::new().dimmed(),
            Role::Strong => Ansi::new().bold(),
        };
        format!("{}{text}{}", ansi.render(), ansi.render_reset())
    }

    pub(crate) fn dot(self) -> &'static str {
        if self.unicode { "\u{b7}" } else { "-" }
    }

    pub(crate) fn arrow(self) -> &'static str {
        if self.unicode { "\u{2192}" } else { "->" }
    }

    pub(crate) fn ok(self) -> String {
        self.paint(Role::Success, if self.unicode { "\u{2713}" } else { "ok" })
    }

    fn warn(self) -> String {
        self.paint(Role::Warning, "!")
    }

    fn fail(self) -> String {
        self.paint(Role::Failure, if self.unicode { "\u{2717}" } else { "x" })
    }

    /// A left-hand label in the eight-column gutter the session's blocks share.
    fn label(self, text: &str) -> String {
        format!(
            "{}{}",
            self.paint(Role::Dim, text),
            " ".repeat(8 - text.len())
        )
    }
}

const GUTTER: &str = "        ";

fn profile_name(profile: Profile) -> &'static str {
    match profile {
        Profile::Balanced => "balanced",
        Profile::Economy => "economy",
        Profile::Performance => "performance",
        Profile::LocalOnly => "local-only",
        Profile::Manual => "manual",
    }
}

/// The first line of a session: the project and how it will route.
pub fn header(style: Style, root: &str, profile: Profile, effort: Effort) -> String {
    let dot = style.dot();
    format!(
        "{}  {}  {dot}  {} {dot} effort {}",
        style.paint(Role::Strong, "iRoute"),
        terminal_text(root),
        profile_name(profile),
        effort_name(effort),
    )
}

/// Whether the project and its providers are in order, with each warning on
/// a line of its own.
pub fn checklist(style: Style, readiness: &Readiness) -> String {
    let dot = style.dot();
    let mut items = vec![if readiness.initialized {
        format!("{} project", style.ok())
    } else {
        format!("{} project not initialized", style.fail())
    }];
    if readiness.providers.is_empty() {
        items.push(format!("{} no provider configured", style.fail()));
    }
    for provider in &readiness.providers {
        let id = terminal_text(&provider.id);
        items.push(match (provider.state, provider.models) {
            (ProviderState::Ready, Some(0)) => format!("{} {id} has no models", style.warn()),
            (ProviderState::Ready, Some(1)) => format!("{} {id} {dot} 1 model", style.ok()),
            (ProviderState::Ready, models) => format!(
                "{} {id} {dot} {} models",
                style.ok(),
                models.unwrap_or_default()
            ),
            (ProviderState::Unreachable, _) => format!("{} {id} unreachable", style.fail()),
            (ProviderState::Unchecked, _) => style.paint(Role::Dim, &format!("{id} not checked")),
        });
    }
    let mut text = format!("{}{}", style.label("Setup"), items.join("   "));
    for warning in &readiness.warnings {
        let message = match warning {
            Warning::SingleModel => {
                format!("one model available {dot} every task will use it")
            }
            Warning::SlotProviderMissing { position } => format!(
                "{} slot points to a provider that is not configured",
                position.name()
            ),
            // The provider's own item already says it is unreachable.
            Warning::ProviderUnreachable { .. } => continue,
            Warning::EffortFixed { effort } => format!(
                "effort fixed at {} {dot} /effort auto lets iRoute choose",
                effort_name(*effort)
            ),
        };
        text.push_str(&format!("\n{GUTTER}{} {message}", style.warn()));
    }
    if readiness.remote_run {
        text.push_str(&format!(
            "\n{GUTTER}{}",
            style.paint(
                Role::Dim,
                "Remote providers work with: iroute run --allow-remote"
            )
        ));
    }
    text
}

/// The four slots and what each is bound to, in two aligned columns.
pub fn slots(style: Style, readiness: &Readiness) -> String {
    let binding = |position: Position| {
        readiness
            .slots
            .iter()
            .find(|slot| slot.position == position)
            .map_or_else(String::new, |slot| terminal_text(&slot.binding))
    };
    let rows = [
        (Position::Architect, Position::Executor),
        (Position::Worker, Position::Scout),
    ];
    let width = rows
        .iter()
        .map(|(left, _)| binding(*left).chars().count())
        .max()
        .unwrap_or_default();
    let lines: Vec<String> = rows
        .iter()
        .enumerate()
        .map(|(index, (left, right))| {
            let bound = binding(*left);
            let padding = " ".repeat(width - bound.chars().count());
            format!(
                "{}{:<9}  {}{padding}        {:<8}  {}",
                if index == 0 {
                    style.label("Slots")
                } else {
                    GUTTER.to_owned()
                },
                left.name(),
                style.paint(Role::Accent, &bound),
                right.name(),
                style.paint(Role::Accent, &binding(*right)),
            )
        })
        .collect();
    lines.join("\n")
}

/// The task a goal was taken to be and the route that followed from it.
///
/// `same_model` says that the check was done by the model that wrote the
/// draft, which happens when no other model is available. The line says so
/// rather than letting the check read as an independent one.
pub fn route_lines(style: Style, route: &TaskRouteRecord, same_model: bool) -> String {
    let dot = style.dot();
    let risk = terminal_text(&route.risk);
    let risk = if risk == "high" {
        style.paint(Role::Warning, &format!("risk {risk}"))
    } else {
        format!("risk {risk}")
    };
    let mut text = format!(
        "{}  {} {dot} complexity {} {dot} {risk}\n{}  {} {} {} {dot} effort {}",
        style.paint(Role::Dim, "Task "),
        terminal_text(&route.label),
        route.complexity,
        style.paint(Role::Dim, "Route"),
        terminal_text(&route.slot),
        style.arrow(),
        style.paint(
            Role::Accent,
            &format!(
                "{}/{}",
                terminal_text(&route.provider),
                terminal_text(&route.model)
            )
        ),
        effort_name(route.effort),
    );
    if let Some(slot) = &route.checked_by {
        text.push_str(&format!(" {dot} checked by {}", terminal_text(slot)));
        if same_model {
            text.push_str(" (same model)");
        }
    } else if let Some(reason) = unchecked(route) {
        text.push_str(&format!(" {dot} {reason}"));
    }
    text
}

/// What to say when a high-risk goal ran without the automatic check.
fn unchecked(route: &TaskRouteRecord) -> Option<&'static str> {
    (route.unchecked.as_deref() == Some("reuse")).then_some("not checked (--reuse)")
}

/// A path as shown to someone working in `base`: from there when it is
/// inside, in full otherwise.
pub fn relative(path: &Path, base: &Path) -> String {
    match path.strip_prefix(base) {
        Ok(inside) if !inside.as_os_str().is_empty() => inside.display().to_string(),
        _ => path.display().to_string(),
    }
}

/// What a result says about its route. Live progress shows the task and the
/// route before the run starts, so after it only the check is left to say:
/// which slot did it, and whether it was the model that wrote the draft.
pub fn result_route(
    style: Style,
    route: &TaskRouteRecord,
    same_model: bool,
    already_shown: bool,
) -> Option<String> {
    if !already_shown {
        return Some(route_lines(style, route, same_model));
    }
    let label = style.paint(Role::Dim, "Check");
    let Some(slot) = &route.checked_by else {
        return unchecked(route).map(|reason| format!("{label}  {reason}"));
    };
    let mut text = format!("{label}  {}", terminal_text(slot));
    if same_model {
        text.push_str(" (same model)");
    }
    Some(text)
}

/// Why a goal typed in the session could not run, or `None` when it could.
pub fn setup_offer(readiness: &Readiness) -> Option<&'static str> {
    Some(match readiness.session_goal {
        SessionGoal::Ready | SessionGoal::Unchecked => return None,
        SessionGoal::NotInitialized => "This folder is not set up for iRoute yet.",
        SessionGoal::NoLocalProvider if readiness.remote_run => {
            "A session uses local models, and none is configured. Your API provider works with: iroute run --allow-remote"
        }
        SessionGoal::NoLocalProvider => {
            "No model provider is configured, so iRoute cannot run a task yet."
        }
        SessionGoal::LocalProviderUnreachable => {
            "The local model provider is not answering. Start it, then try again."
        }
        SessionGoal::NoLocalModel => {
            "The local model provider has no models yet. Add one, then try again."
        }
        SessionGoal::ManualNeedsPinnedWorker => {
            "The manual profile needs a model pinned to the worker slot."
        }
        SessionGoal::LocalOnlyNeedsIsolatedRuntime => {
            "The local-only profile needs an isolated model runtime."
        }
    })
}

/// Whether the guided setup can fix what stands in the way.
pub fn setup_helps(goal: SessionGoal) -> bool {
    matches!(
        goal,
        SessionGoal::NotInitialized | SessionGoal::NoLocalProvider
    )
}

/// The closing lines of a finished run.
pub fn outcome(style: Style, summary: &str, tokens: Option<u64>, path: &str) -> String {
    let mut text = format!("{} Verified   {}", style.ok(), terminal_text(summary));
    if let Some(tokens) = tokens {
        text.push_str(&format!(" {} {} tokens", style.dot(), grouped(tokens)));
    }
    format!(
        "{text}\n    {}",
        style.paint(Role::Dim, &terminal_text(path))
    )
}

/// A failed command: its code, what happened, and what to try.
pub fn failure(style: Style, code: &str, message: &str, hint: Option<&str>) -> String {
    let mut text = format!(
        "{} {}  {}",
        style.fail(),
        terminal_text(code),
        terminal_text(message)
    );
    if let Some(hint) = hint {
        text.push_str(&format!("\n  Try {}", terminal_text(hint)));
    }
    text
}

pub fn prompt(style: Style) -> String {
    format!(
        "{} ",
        style.paint(Role::Accent, if style.unicode { "\u{203a}" } else { ">" })
    )
}

/// The session's commands, with the command names picked out in colour.
pub fn help(style: Style) -> String {
    HELP.lines()
        .map(|line| match line.split_at_checked(17) {
            Some((command, description)) if line.starts_with('/') => {
                format!("{}{description}", style.paint(Role::Accent, command))
            }
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The number with a comma between each group of three digits.
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut groups = Vec::new();
    let mut rest = digits.as_str();
    while rest.len() > 3 {
        let (head, tail) = rest.split_at(rest.len() - 3);
        groups.push(tail);
        rest = head;
    }
    groups.push(rest);
    groups.reverse();
    groups.join(",")
}

#[cfg(test)]
mod tests {
    use iroute_app::readiness::{ProviderReadiness, SlotReadiness};

    use super::*;

    const UNICODE: Style = Style {
        color: false,
        unicode: true,
    };
    const COLOR: Style = Style {
        color: true,
        unicode: true,
    };

    fn route() -> TaskRouteRecord {
        TaskRouteRecord {
            label: "review".into(),
            rule: "review".into(),
            complexity: 4,
            risk: "high".into(),
            slot: "architect".into(),
            effort: Effort::Max,
            provider: "ollama".into(),
            model: "big".into(),
            checked_by: Some("executor".into()),
            unchecked: None,
        }
    }

    fn provider(id: &str, state: ProviderState, models: Option<usize>) -> ProviderReadiness {
        ProviderReadiness {
            id: id.into(),
            kind: "ollama".into(),
            state,
            models,
        }
    }

    /// An initialized project with one reachable provider and `auto` slots.
    fn ready() -> Readiness {
        Readiness {
            initialized: true,
            profile: Profile::Balanced,
            effort: Effort::Auto,
            providers: vec![provider("ollama", ProviderState::Ready, Some(3))],
            slots: Position::ALL
                .into_iter()
                .map(|position| SlotReadiness {
                    position,
                    binding: "auto".into(),
                    provider_configured: true,
                })
                .collect(),
            session_goal: SessionGoal::Ready,
            remote_run: false,
            warnings: vec![],
        }
    }

    /// Removes the colour sequences this module writes.
    fn uncoloured(text: &str) -> String {
        let mut plain = String::new();
        let mut rest = text;
        while let Some(start) = rest.find("\u{1b}[") {
            plain.push_str(&rest[..start]);
            let end = rest[start..].find('m').expect("an unterminated sequence");
            rest = &rest[start + end + 1..];
        }
        plain + rest
    }

    #[test]
    fn route_lines_are_ascii_when_plain_and_use_symbols_with_unicode() {
        assert_eq!(
            route_lines(Style::PLAIN, &route(), false),
            "Task   review - complexity 4 - risk high\nRoute  architect -> ollama/big - effort max - checked by executor"
        );
        assert_eq!(
            route_lines(UNICODE, &route(), false),
            "Task   review \u{b7} complexity 4 \u{b7} risk high\nRoute  architect \u{2192} ollama/big \u{b7} effort max \u{b7} checked by executor"
        );
        let unchecked = TaskRouteRecord {
            checked_by: None,
            ..route()
        };
        assert!(route_lines(Style::PLAIN, &unchecked, false).ends_with("effort max"));
        assert!(route_lines(Style::PLAIN, &unchecked, true).ends_with("effort max"));
        assert!(
            route_lines(Style::PLAIN, &route(), true).ends_with("checked by executor (same model)")
        );
    }

    #[test]
    fn a_result_repeats_the_route_only_when_progress_did_not_show_it() {
        let whole = route_lines(UNICODE, &route(), true);
        assert_eq!(result_route(UNICODE, &route(), true, false), Some(whole));
        assert_eq!(
            result_route(Style::PLAIN, &route(), false, true).as_deref(),
            Some("Check  executor")
        );
        assert_eq!(
            result_route(Style::PLAIN, &route(), true, true).as_deref(),
            Some("Check  executor (same model)")
        );
        let unchecked = TaskRouteRecord {
            checked_by: None,
            ..route()
        };
        assert_eq!(result_route(Style::PLAIN, &unchecked, true, true), None);
        let hostile = TaskRouteRecord {
            checked_by: Some("ex\u{1b}[2Jec".into()),
            ..route()
        };
        assert_eq!(
            result_route(Style::PLAIN, &hostile, false, true).as_deref(),
            Some("Check  ex[2Jec")
        );
    }

    #[test]
    fn a_path_inside_the_working_folder_is_shown_from_there() {
        let base = Path::new("/work/project");
        assert_eq!(
            relative(
                Path::new("/work/project/.iroute/artifacts/run-1/a.md"),
                base
            ),
            ".iroute/artifacts/run-1/a.md"
        );
        assert_eq!(
            relative(Path::new("/elsewhere/a.md"), base),
            "/elsewhere/a.md"
        );
        assert_eq!(relative(Path::new("/work/project"), base), "/work/project");
        assert_eq!(
            relative(Path::new("/work/project-2/a.md"), base),
            "/work/project-2/a.md"
        );
    }

    #[test]
    fn a_high_risk_route_says_when_reuse_left_the_check_out() {
        let reused = TaskRouteRecord {
            checked_by: None,
            unchecked: Some("reuse".into()),
            ..route()
        };
        assert!(
            route_lines(Style::PLAIN, &reused, false)
                .ends_with("- effort max - not checked (--reuse)")
        );
        assert!(
            route_lines(UNICODE, &reused, false)
                .ends_with("\u{b7} effort max \u{b7} not checked (--reuse)")
        );
        assert_eq!(
            result_route(Style::PLAIN, &reused, false, true).as_deref(),
            Some("Check  not checked (--reuse)")
        );
    }

    #[test]
    fn header_and_prompt() {
        assert_eq!(
            header(Style::PLAIN, "/p/app", Profile::Balanced, Effort::Auto),
            "iRoute  /p/app  -  balanced - effort auto"
        );
        assert_eq!(
            header(UNICODE, "/p/app", Profile::LocalOnly, Effort::High),
            "iRoute  /p/app  \u{b7}  local-only \u{b7} effort high"
        );
        assert_eq!(prompt(Style::PLAIN), "> ");
        assert_eq!(prompt(UNICODE), "\u{203a} ");
    }

    #[test]
    fn checklist_shows_the_project_and_each_provider() {
        assert_eq!(
            checklist(Style::PLAIN, &ready()),
            "Setup   ok project   ok ollama - 3 models"
        );
        assert_eq!(
            checklist(UNICODE, &ready()),
            "Setup   \u{2713} project   \u{2713} ollama \u{b7} 3 models"
        );
        let unreachable = Readiness {
            providers: vec![provider("ollama", ProviderState::Unreachable, None)],
            session_goal: SessionGoal::LocalProviderUnreachable,
            warnings: vec![Warning::ProviderUnreachable {
                id: "ollama".into(),
            }],
            ..ready()
        };
        assert_eq!(
            checklist(Style::PLAIN, &unreachable),
            "Setup   ok project   x ollama unreachable"
        );
        let unchecked = Readiness {
            providers: vec![provider("ollama", ProviderState::Unchecked, None)],
            session_goal: SessionGoal::Unchecked,
            ..ready()
        };
        assert_eq!(
            checklist(Style::PLAIN, &unchecked),
            "Setup   ok project   ollama not checked"
        );
        let empty = Readiness {
            providers: vec![provider("ollama", ProviderState::Ready, Some(0))],
            session_goal: SessionGoal::NoLocalModel,
            ..ready()
        };
        assert_eq!(
            checklist(Style::PLAIN, &empty),
            "Setup   ok project   ! ollama has no models"
        );
        let fresh = Readiness {
            initialized: false,
            providers: vec![],
            session_goal: SessionGoal::NotInitialized,
            ..ready()
        };
        assert_eq!(
            checklist(Style::PLAIN, &fresh),
            "Setup   x project not initialized   x no provider configured"
        );
    }

    #[test]
    fn checklist_lists_each_warning_and_the_remote_note_on_its_own_line() {
        let warned = Readiness {
            providers: vec![provider("ollama", ProviderState::Ready, Some(1))],
            remote_run: true,
            warnings: vec![
                Warning::SingleModel,
                Warning::SlotProviderMissing {
                    position: Position::Worker,
                },
                Warning::ProviderUnreachable { id: "gone".into() },
                Warning::EffortFixed {
                    effort: Effort::Medium,
                },
            ],
            ..ready()
        };
        assert_eq!(
            checklist(Style::PLAIN, &warned),
            "Setup   ok project   ok ollama - 1 model\n        ! one model available - every task will use it\n        ! worker slot points to a provider that is not configured\n        ! effort fixed at medium - /effort auto lets iRoute choose\n        Remote providers work with: iroute run --allow-remote"
        );
    }

    #[test]
    fn slots_are_two_aligned_columns() {
        assert_eq!(
            slots(Style::PLAIN, &ready()),
            "Slots   architect  auto        executor  auto\n        worker     auto        scout     auto"
        );
        let mut pinned = ready();
        pinned.slots[0].binding = "ollama/qwen2.5:32b".into();
        assert_eq!(
            slots(Style::PLAIN, &pinned),
            "Slots   architect  ollama/qwen2.5:32b        executor  auto\n        worker     auto                      scout     auto"
        );
    }

    #[test]
    fn setup_offer_gives_the_first_reason_a_session_goal_cannot_run() {
        let with = |session_goal, remote_run| Readiness {
            session_goal,
            remote_run,
            ..ready()
        };
        assert_eq!(setup_offer(&with(SessionGoal::Ready, false)), None);
        assert_eq!(setup_offer(&with(SessionGoal::Unchecked, false)), None);
        assert_eq!(
            setup_offer(&with(SessionGoal::NotInitialized, false)),
            Some("This folder is not set up for iRoute yet.")
        );
        assert_eq!(
            setup_offer(&with(SessionGoal::NoLocalProvider, false)),
            Some("No model provider is configured, so iRoute cannot run a task yet.")
        );
        assert_eq!(
            setup_offer(&with(SessionGoal::NoLocalProvider, true)),
            Some(
                "A session uses local models, and none is configured. Your API provider works with: iroute run --allow-remote"
            )
        );
        assert_eq!(
            setup_offer(&with(SessionGoal::LocalProviderUnreachable, false)),
            Some("The local model provider is not answering. Start it, then try again.")
        );
        assert_eq!(
            setup_offer(&with(SessionGoal::NoLocalModel, false)),
            Some("The local model provider has no models yet. Add one, then try again.")
        );
        assert_eq!(
            setup_offer(&with(SessionGoal::ManualNeedsPinnedWorker, false)),
            Some("The manual profile needs a model pinned to the worker slot.")
        );
        assert_eq!(
            setup_offer(&with(SessionGoal::LocalOnlyNeedsIsolatedRuntime, false)),
            Some("The local-only profile needs an isolated model runtime.")
        );
        assert!(setup_helps(SessionGoal::NotInitialized));
        assert!(setup_helps(SessionGoal::NoLocalProvider));
        assert!(!setup_helps(SessionGoal::LocalProviderUnreachable));
        assert!(!setup_helps(SessionGoal::Ready));
    }

    #[test]
    fn outcome_and_failure_lines() {
        assert_eq!(
            outcome(Style::PLAIN, "report saved", Some(1840), "/p/report.md"),
            "ok Verified   report saved - 1,840 tokens\n    /p/report.md"
        );
        assert_eq!(
            outcome(UNICODE, "report saved", None, "/p/report.md"),
            "\u{2713} Verified   report saved\n    /p/report.md"
        );
        assert_eq!(
            outcome(Style::PLAIN, "report saved", Some(1_234_567), "r"),
            "ok Verified   report saved - 1,234,567 tokens\n    r"
        );
        assert_eq!(
            failure(Style::PLAIN, "provider_unavailable", "msg", Some("/setup")),
            "x provider_unavailable  msg\n  Try /setup"
        );
        assert_eq!(
            failure(UNICODE, "incomplete_report", "msg", None),
            "\u{2717} incomplete_report  msg"
        );
    }

    #[test]
    fn help_lists_setup_and_the_other_commands() {
        let text = help(Style::PLAIN);
        assert!(text.starts_with("Type a goal to run a report.\n/review [path]   "));
        assert!(text.contains("\n/setup           Set up a provider and models\n"));
        assert!(text.ends_with("/exit            Close the session"));
    }

    #[test]
    fn colour_wraps_the_same_text_and_nothing_else() {
        let warned = Readiness {
            warnings: vec![Warning::SingleModel],
            remote_run: true,
            ..ready()
        };
        for (coloured, plain) in [
            (
                header(COLOR, "/p", Profile::Balanced, Effort::Auto),
                header(UNICODE, "/p", Profile::Balanced, Effort::Auto),
            ),
            (checklist(COLOR, &warned), checklist(UNICODE, &warned)),
            (slots(COLOR, &ready()), slots(UNICODE, &ready())),
            (
                route_lines(COLOR, &route(), true),
                route_lines(UNICODE, &route(), true),
            ),
            (
                outcome(COLOR, "report saved", Some(12), "/p/r.md"),
                outcome(UNICODE, "report saved", Some(12), "/p/r.md"),
            ),
            (
                failure(COLOR, "code", "msg", Some("/setup")),
                failure(UNICODE, "code", "msg", Some("/setup")),
            ),
            (prompt(COLOR), prompt(UNICODE)),
            (help(COLOR), help(UNICODE)),
        ] {
            assert!(coloured.contains("\u{1b}["), "{coloured:?}");
            assert_eq!(uncoloured(&coloured), plain);
        }
    }

    #[test]
    fn detect_follows_the_terminal_the_flag_and_the_environment() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let utf8 = &[("LANG", "en_US.UTF-8")];
        assert_eq!(Style::detect(false, false, env(utf8)), Style::PLAIN);
        assert_eq!(Style::detect(true, false, env(utf8)), COLOR);
        assert_eq!(Style::detect(true, true, env(utf8)), UNICODE);
        assert_eq!(
            Style::detect(
                true,
                false,
                env(&[("LANG", "en_US.UTF-8"), ("NO_COLOR", "1")])
            ),
            UNICODE
        );
        assert_eq!(
            Style::detect(
                true,
                false,
                env(&[("LANG", "en_US.UTF-8"), ("NO_COLOR", "")])
            ),
            COLOR
        );
        assert_eq!(
            Style::detect(
                true,
                false,
                env(&[("LANG", "en_US.utf8"), ("TERM", "dumb")])
            ),
            UNICODE
        );
        let ascii_colour = Style {
            color: true,
            unicode: false,
        };
        assert_eq!(
            Style::detect(true, false, env(&[("LANG", "C")])),
            ascii_colour
        );
        assert_eq!(Style::detect(true, false, env(&[])), ascii_colour);
        assert_eq!(
            Style::detect(
                true,
                false,
                env(&[("LC_ALL", "C"), ("LANG", "en_US.UTF-8")])
            ),
            ascii_colour
        );
        assert_eq!(
            Style::detect(
                true,
                false,
                env(&[("LC_ALL", ""), ("LC_CTYPE", "de_DE.UTF-8")])
            ),
            COLOR
        );
    }

    #[test]
    fn hostile_names_are_filtered_in_every_piece() {
        let hostile = "ev\u{1b}[31mil\u{202e}";
        let mut readiness = ready();
        readiness.providers[0].id = hostile.into();
        readiness.slots[0].binding = hostile.into();
        let route = TaskRouteRecord {
            model: hostile.into(),
            ..route()
        };
        for style in [Style::PLAIN, UNICODE, COLOR] {
            for text in [
                checklist(style, &readiness),
                slots(style, &readiness),
                route_lines(style, &route, false),
                header(style, hostile, Profile::Balanced, Effort::Auto),
                outcome(style, hostile, None, hostile),
                failure(style, "code", hostile, Some(hostile)),
            ] {
                let plain = uncoloured(&text);
                assert!(plain.contains("ev[31mil"), "{plain:?}");
                assert!(
                    !plain.contains('\u{1b}') && !plain.contains('\u{202e}'),
                    "{plain:?}"
                );
            }
        }
        assert_eq!(
            terminal_text("Hello\u{001b}\u{202e}\nWorld"),
            "Hello\nWorld"
        );
    }
}
