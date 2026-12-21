//! Decides what kind of task a goal is, from its wording alone.
//!
//! The rules are deliberately simple and deterministic: the same goal always
//! gets the same slot and effort, and no model is asked. A goal that matches
//! no rule gets the `default` rule, which is a distinct outcome so that a
//! later version can hand exactly those goals to a model.

use iroute_core::{Effort, Position, report::ReviewFocus};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Risk {
    Low,
    Medium,
    High,
}

impl Risk {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TaskCommand {
    Goal,
    Review(ReviewFocus),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Classification {
    pub label: &'static str,
    pub rule: &'static str,
    pub complexity: u8,
    pub risk: Risk,
    pub position: Position,
    pub effort: Effort,
}

struct Rule {
    name: &'static str,
    label: &'static str,
    position: Position,
    effort: Effort,
    complexity: u8,
    risk: Risk,
    phrases: &'static [&'static str],
}

/// Checked in this order; the first rule with a matching phrase wins.
const RULES: [Rule; 4] = [
    Rule {
        name: "change",
        label: "change",
        position: Position::Executor,
        effort: Effort::High,
        complexity: 3,
        risk: Risk::Medium,
        phrases: &[
            "fix",
            "implement",
            "refactor",
            "debug",
            "patch",
            "migrate",
            "rewrite",
        ],
    },
    Rule {
        name: "review",
        label: "review",
        position: Position::Architect,
        effort: Effort::High,
        complexity: 3,
        risk: Risk::Medium,
        phrases: &[
            "review",
            "audit",
            "assess",
            "evaluate",
            "design",
            "architecture",
            "compare",
            "root cause",
            "security",
            "vulnerability",
        ],
    },
    Rule {
        name: "explain",
        label: "explain",
        position: Position::Worker,
        effort: Effort::Medium,
        complexity: 2,
        risk: Risk::Low,
        phrases: &["explain", "describe", "document", "how does", "write tests"],
    },
    Rule {
        name: "summary",
        label: "summary",
        position: Position::Worker,
        effort: Effort::Low,
        complexity: 1,
        risk: Risk::Low,
        phrases: &[
            "summarize",
            "summarise",
            "extract",
            "list",
            "count",
            "what is",
        ],
    },
];

const DEFAULT: Rule = Rule {
    name: "default",
    label: "general",
    position: Position::Worker,
    effort: Effort::Medium,
    complexity: 2,
    risk: Risk::Low,
    phrases: &[],
};

const REVIEW: usize = 1;

/// A goal that names one of these is high risk. Each also matches with a
/// trailing "s", so "credentials" counts and "author" does not.
const RISK_WORDS: [&str; 10] = [
    "security",
    "vulnerability",
    "vulnerabilities",
    "credential",
    "secret",
    "password",
    "auth",
    "authentication",
    "production",
    "delete",
];

pub fn classify(
    goal: &str,
    command: TaskCommand,
    input_bytes: u64,
    input_limit: u64,
) -> Classification {
    let words = words(goal);
    let rule = match command {
        TaskCommand::Review(_) => &RULES[REVIEW],
        TaskCommand::Goal => RULES
            .iter()
            .find(|rule| rule.phrases.iter().any(|phrase| contains(&words, phrase)))
            .unwrap_or(&DEFAULT),
    };
    let risky_wording = words.iter().any(|word| {
        RISK_WORDS
            .iter()
            .any(|risk| word == risk || word.strip_suffix('s') == Some(risk))
    });
    let risk = if risky_wording || command == TaskCommand::Review(ReviewFocus::Security) {
        Risk::High
    } else {
        rule.risk
    };
    let large_input = input_bytes.saturating_mul(2) > input_limit;
    let complexity =
        (rule.complexity + u8::from(large_input) + u8::from(risk == Risk::High)).min(5);
    let effort = if complexity >= 4 {
        raise(rule.effort)
    } else {
        rule.effort
    };
    Classification {
        label: rule.label,
        rule: rule.name,
        complexity,
        risk,
        position: rule.position,
        effort,
    }
}

/// One level up, stopping at `max`. `auto` is not a level and stays as it is.
pub fn raise(effort: Effort) -> Effort {
    match effort {
        Effort::Low => Effort::Medium,
        Effort::Medium => Effort::High,
        Effort::High | Effort::Max => Effort::Max,
        Effort::Auto => Effort::Auto,
    }
}

pub const fn effort_name(effort: Effort) -> &'static str {
    match effort {
        Effort::Auto => "auto",
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Max => "max",
    }
}

/// The slot that checks a high-risk draft written by `route`.
pub fn check_position(route: Position) -> Position {
    if route == Position::Architect {
        Position::Executor
    } else {
        Position::Architect
    }
}

pub fn label_for_rule(rule: &str) -> Option<&'static str> {
    RULES
        .iter()
        .chain([&DEFAULT])
        .find(|candidate| candidate.name == rule)
        .map(|candidate| candidate.label)
}

fn words(goal: &str) -> Vec<String> {
    goal.to_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn contains(words: &[String], phrase: &str) -> bool {
    let phrase: Vec<&str> = phrase.split(' ').collect();
    words
        .windows(phrase.len())
        .any(|window| window.iter().map(String::as_str).eq(phrase.iter().copied()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Effort::{Auto, High, Low, Max, Medium};
    use Position::{Architect, Executor, Worker};

    fn goal(text: &str) -> Classification {
        classify(text, TaskCommand::Goal, 0, 8192)
    }

    #[test]
    fn each_rule_sets_slot_effort_complexity_and_risk() {
        for (text, rule, label, position, effort, complexity, risk) in [
            (
                "Fix the login bug",
                "change",
                "change",
                Executor,
                High,
                3,
                Risk::Medium,
            ),
            (
                "REFACTOR the module",
                "change",
                "change",
                Executor,
                High,
                3,
                Risk::Medium,
            ),
            (
                "Review the parser design",
                "review",
                "review",
                Architect,
                High,
                3,
                Risk::Medium,
            ),
            (
                "Find the root cause of the crash",
                "review",
                "review",
                Architect,
                High,
                3,
                Risk::Medium,
            ),
            (
                "Review and fix the parser",
                "change",
                "change",
                Executor,
                High,
                3,
                Risk::Medium,
            ),
            (
                "Explain how the cache works",
                "explain",
                "explain",
                Worker,
                Medium,
                2,
                Risk::Low,
            ),
            (
                "How does routing work",
                "explain",
                "explain",
                Worker,
                Medium,
                2,
                Risk::Low,
            ),
            (
                "Write tests for the parser",
                "explain",
                "explain",
                Worker,
                Medium,
                2,
                Risk::Low,
            ),
            (
                "Summarize the notes",
                "summary",
                "summary",
                Worker,
                Low,
                1,
                Risk::Low,
            ),
            (
                "What is a slot",
                "summary",
                "summary",
                Worker,
                Low,
                1,
                Risk::Low,
            ),
            (
                "Draft a report",
                "default",
                "general",
                Worker,
                Medium,
                2,
                Risk::Low,
            ),
            (
                "Prefix handling in the checklist",
                "default",
                "general",
                Worker,
                Medium,
                2,
                Risk::Low,
            ),
            (
                "The author wrote a note",
                "default",
                "general",
                Worker,
                Medium,
                2,
                Risk::Low,
            ),
            (
                "Summarize the auth notes",
                "summary",
                "summary",
                Worker,
                Low,
                2,
                Risk::High,
            ),
            (
                "Review the security of the login",
                "review",
                "review",
                Architect,
                Max,
                4,
                Risk::High,
            ),
            (
                "Delete the production cache entry",
                "default",
                "general",
                Worker,
                Medium,
                3,
                Risk::High,
            ),
        ] {
            let found = goal(text);
            assert_eq!(
                (
                    found.rule,
                    found.label,
                    found.position,
                    found.effort,
                    found.complexity,
                    found.risk
                ),
                (rule, label, position, effort, complexity, risk),
                "{text}"
            );
        }
    }

    #[test]
    fn risk_words_match_whole_words_and_their_plurals_only() {
        for text in [
            "Rotate the credentials",
            "List the known vulnerabilities",
            "Where are the secrets kept",
            "Check the password rules",
        ] {
            assert_eq!(goal(text).risk, Risk::High, "{text}");
        }
        for text in [
            "The author wrote a note",
            "An authoritative source",
            "A secretary took notes",
            "Productionize later",
        ] {
            assert_eq!(goal(text).risk, Risk::Low, "{text}");
        }
    }

    #[test]
    fn input_larger_than_half_the_limit_adds_one_to_complexity() {
        assert_eq!(
            classify("Summarize the notes", TaskCommand::Goal, 4097, 8192).complexity,
            2
        );
        assert_eq!(
            classify("Summarize the notes", TaskCommand::Goal, 4096, 8192).complexity,
            1
        );
        let large = classify("Review the design", TaskCommand::Goal, 5000, 8192);
        assert_eq!((large.complexity, large.effort), (4, Max));
        assert_eq!(
            classify("Review the security design", TaskCommand::Goal, 5000, 8192).complexity,
            5
        );
    }

    #[test]
    fn a_review_command_uses_the_review_rule_whatever_the_goal_says() {
        let quality = classify(
            "anything",
            TaskCommand::Review(ReviewFocus::Quality),
            0,
            8192,
        );
        assert_eq!(
            (quality.rule, quality.position, quality.effort, quality.risk),
            ("review", Architect, High, Risk::Medium)
        );
        let architecture = classify(
            "Summarize the notes",
            TaskCommand::Review(ReviewFocus::Architecture),
            0,
            8192,
        );
        assert_eq!(
            (architecture.rule, architecture.position),
            ("review", Architect)
        );
        let security = classify(
            "anything",
            TaskCommand::Review(ReviewFocus::Security),
            0,
            8192,
        );
        assert_eq!(
            (security.risk, security.complexity, security.effort),
            (Risk::High, 4, Max)
        );
    }

    #[test]
    fn helpers_raise_effort_pick_the_checking_slot_and_name_labels() {
        assert_eq!(
            [
                raise(Low),
                raise(Medium),
                raise(High),
                raise(Max),
                raise(Auto)
            ],
            [Medium, High, Max, Max, Auto]
        );
        assert_eq!(
            [
                check_position(Architect),
                check_position(Executor),
                check_position(Worker)
            ],
            [Executor, Architect, Architect]
        );
        assert_eq!(
            [
                label_for_rule("default"),
                label_for_rule("summary"),
                label_for_rule("nope")
            ],
            [Some("general"), Some("summary"), None]
        );
        assert_eq!(
            [Risk::Low.name(), Risk::Medium.name(), Risk::High.name()],
            ["low", "medium", "high"]
        );
        assert_eq!(
            [Auto, Low, Medium, High, Max].map(effort_name),
            ["auto", "low", "medium", "high", "max"]
        );
    }
}
