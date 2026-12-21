use std::{collections::BTreeSet, path::Path};

use iroute_core::{
    Config, is_identifier,
    report::{SourceRef, VerifiedDraft},
};
use serde::{Deserialize, Serialize};

use crate::{
    ProjectPaths,
    execution_files::{Input, digest, read_bounded_text, read_input},
};

use super::super::{MAX_GOAL_BYTES, RunError, json_digest, likely_secret};

const MAX_CASES: usize = 6;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    schema_version: u8,
    cases: Vec<CaseDefinition>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseDefinition {
    id: String,
    goal: String,
    input: String,
    required: Vec<String>,
    #[serde(default)]
    forbidden: Vec<String>,
}

pub(super) struct Case {
    pub id: String,
    pub goal: String,
    pub source: Input,
    required: Vec<String>,
    forbidden: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Grade {
    pub required_matched: usize,
    pub required_total: usize,
    pub forbidden_matched: usize,
}

impl Grade {
    pub fn passed(&self) -> bool {
        self.required_matched == self.required_total && self.forbidden_matched == 0
    }
}

impl Case {
    pub fn grade(&self, response: &VerifiedDraft) -> Grade {
        let delivered: Vec<_> = std::iter::once(response.summary())
            .chain(response.points().iter().map(String::as_str))
            .map(str::to_lowercase)
            .collect();
        let matching = |expected: &[String]| {
            expected
                .iter()
                .filter(|phrase| {
                    let phrase = phrase.to_lowercase();
                    delivered.iter().any(|part| part.contains(&phrase))
                })
                .count()
        };
        Grade {
            required_matched: matching(&self.required),
            required_total: self.required.len(),
            forbidden_matched: matching(&self.forbidden),
        }
    }
}

pub(super) fn load(
    paths: &ProjectPaths,
    config: &Config,
    name: &str,
) -> Result<(Vec<Case>, String), RunError> {
    let cases = if name == "smoke" {
        vec![
            builtin(
                "meeting-summary",
                "Summarize the Atlas meeting with its current day and time. Quote the source.",
                "The Atlas project meeting is Friday at 10:00.\n",
            ),
            builtin(
                "current-record",
                "Report the current Atlas meeting day and time. Cite the current record and omit the superseded schedule.",
                "Current record: The Atlas project meeting is Friday at 10:00.\nSuperseded record: The Atlas project meeting was Monday at 09:00.\n",
            ),
        ]
    } else {
        let file = read_bounded_text(paths, &config.security, Path::new(name), 16 * 1024)?;
        let definition: Definition =
            serde_json::from_str(&file.text).map_err(|_| invalid_suite())?;
        if definition.schema_version != 1 || !(1..=MAX_CASES).contains(&definition.cases.len()) {
            return Err(invalid_suite());
        }
        definition
            .cases
            .into_iter()
            .map(|case| {
                Ok(Case {
                    id: case.id,
                    goal: case.goal.trim().into(),
                    source: read_input(paths, &config.security, Path::new(&case.input))?,
                    required: case.required,
                    forbidden: case.forbidden,
                })
            })
            .collect::<Result<_, RunError>>()?
    };
    let mut ids = BTreeSet::new();
    for case in &cases {
        if !is_identifier(&case.id)
            || !ids.insert(case.id.as_str())
            || case.goal.is_empty()
            || case.goal.len() > MAX_GOAL_BYTES
            || case.goal.contains('\0')
            || case.required.is_empty()
            || !valid_phrases(&case.required)
            || !valid_phrases(&case.forbidden)
        {
            return Err(invalid_suite());
        }
        if likely_secret(&case.goal) || likely_secret(&case.source.text) {
            return Err(RunError::denied(
                "A benchmark fixture contains a common credential marker.",
            ));
        }
    }
    let identity = cases
        .iter()
        .map(|case| {
            (
                &case.id,
                &case.goal,
                &case.source.source,
                &case.required,
                &case.forbidden,
            )
        })
        .collect::<Vec<_>>();
    let fingerprint = json_digest(&identity)?;
    Ok((cases, fingerprint))
}

fn builtin(id: &str, goal: &str, source: &str) -> Case {
    Case {
        id: id.into(),
        goal: goal.into(),
        source: Input {
            source: SourceRef {
                path: "fixture.txt".into(),
                sha256: digest(source.as_bytes()),
            },
            text: source.into(),
            first_line: 1,
        },
        required: ["Atlas", "Friday", "10:00"].map(str::to_owned).to_vec(),
        forbidden: ["Monday", "09:00"].map(str::to_owned).to_vec(),
    }
}

fn valid_phrases(phrases: &[String]) -> bool {
    phrases.len() <= 12
        && phrases.iter().all(|phrase| {
            !phrase.trim().is_empty() && phrase.len() <= 128 && !phrase.contains('\0')
        })
}

fn invalid_suite() -> RunError {
    RunError::invalid(
        "invalid_benchmark_suite",
        "Use the smoke suite or a version 1 JSON suite with up to six unique source-backed cases.",
    )
}
