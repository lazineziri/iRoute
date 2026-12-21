//! Draws the pieces of iRoute's terminal output.
//!
//! Everything here returns a string for a given `Style`, so each piece can be
//! compared with a literal in tests and the callers never deal with escape
//! sequences. Text that comes from configuration, a provider, or a model is
//! filtered before it is styled.

use iroute_app::{classify::effort_name, execution::TaskRouteRecord};

use crate::terminal_session::terminal_text;

/// How much the output may assume about the terminal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Style {
    pub color: bool,
    pub unicode: bool,
}

impl Style {
    /// For pipes, files and tests: no colour and nothing outside ASCII.
    pub const PLAIN: Self = Self {
        color: false,
        unicode: false,
    };

    fn dot(self) -> &'static str {
        if self.unicode { "\u{b7}" } else { "-" }
    }

    fn arrow(self) -> &'static str {
        if self.unicode { "\u{2192}" } else { "->" }
    }
}

/// The task a goal was taken to be and the route that followed from it.
///
/// `same_model` says that the check was done by the model that wrote the
/// draft, which happens when no other model is available. The line says so
/// rather than letting the check read as an independent one.
pub fn route_lines(style: Style, route: &TaskRouteRecord, same_model: bool) -> String {
    let dot = style.dot();
    let mut text = format!(
        "Task   {} {dot} complexity {} {dot} risk {}\nRoute  {} {} {}/{} {dot} effort {}",
        terminal_text(&route.label),
        route.complexity,
        terminal_text(&route.risk),
        terminal_text(&route.slot),
        style.arrow(),
        terminal_text(&route.provider),
        terminal_text(&route.model),
        effort_name(route.effort),
    );
    if let Some(slot) = &route.checked_by {
        text.push_str(&format!(" {dot} checked by {}", terminal_text(slot)));
        if same_model {
            text.push_str(" (same model)");
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use iroute_core::Effort;

    use super::*;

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
        }
    }

    #[test]
    fn route_lines_are_ascii_when_plain_and_use_symbols_with_unicode() {
        assert_eq!(
            route_lines(Style::PLAIN, &route(), false),
            "Task   review - complexity 4 - risk high\nRoute  architect -> ollama/big - effort max - checked by executor"
        );
        assert_eq!(
            route_lines(
                Style {
                    color: false,
                    unicode: true
                },
                &route(),
                false
            ),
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
    fn route_lines_filter_control_characters_from_names() {
        let hostile = TaskRouteRecord {
            model: "ev\u{1b}[31mil\u{202e}".into(),
            ..route()
        };
        let text = route_lines(Style::PLAIN, &hostile, false);
        assert!(text.contains("ollama/ev[31mil "));
        assert!(!text.contains('\u{1b}') && !text.contains('\u{202e}'));
    }
}
