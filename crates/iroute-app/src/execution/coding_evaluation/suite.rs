use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use iroute_core::{
    Config, is_identifier,
    report::{PatchFile, SourceRef},
};
use serde::{Deserialize, Serialize};

use crate::{
    ProjectPaths, coding,
    execution_files::{digest, relative_path, snapshot_file},
    repository_index::git_head,
    sandbox::{self, EVAL_HIDDEN_ARGS, EVAL_PUBLIC_ARGS},
};

use super::super::{
    RunError,
    cargo_test::{self, Source},
    json_digest, likely_secret,
    patch::prepare_coding_diff,
};
use super::review::{self, IndependentReview, StaticReview};

const HIDDEN_TEST_PATH: &str = "tests/iroute_eval_hidden.rs";
const MAX_CASES: usize = 4;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Arm {
    Direct,
    Routed,
    CodingEngine,
}

impl Arm {
    pub(super) const ALL: [Self; 3] = [Self::Direct, Self::Routed, Self::CodingEngine];

    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Routed => "routed",
            Self::CodingEngine => "coding_engine",
        }
    }
}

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
    target: String,
    hidden_fixture: PathBuf,
    hidden_tests: Vec<String>,
    #[serde(default)]
    require_review: bool,
    candidates: BTreeMap<Arm, Candidate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    patch: PathBuf,
    observation: Option<Observation>,
    review: Option<IndependentReview>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    pub model_revision: String,
    pub conditions: String,
    base_snapshot_sha256: String,
    patch_sha256: String,
    pub elapsed_ms: Option<u64>,
    pub model_calls: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
}

impl Observation {
    fn bound_to(&self, baseline: &str, patch: &str) -> bool {
        self.base_snapshot_sha256 == baseline
            && self.patch_sha256 == patch
            && review::valid_text(&self.model_revision, 120)
            && review::valid_text(&self.conditions, 160)
            && self
                .cost_usd
                .is_none_or(|cost| cost.is_finite() && cost >= 0.0)
    }
}

#[derive(Serialize)]
pub struct EvaluationPreview {
    pub base_commit: String,
    pub image: String,
    pub timeout_seconds: u64,
    pub public_command: &'static [&'static str],
    pub hidden_command: &'static [&'static str],
    pub cases: Vec<CasePreview>,
    pub approval_sha256: String,
}

#[derive(Serialize)]
pub struct CasePreview {
    pub id: String,
    pub goal: String,
    pub target: String,
    pub verification_level: String,
    pub risk: String,
    pub plan_id: String,
    pub plan_sha256: String,
    pub baseline_sha256: String,
    pub baseline_hidden_sha256: String,
    pub hidden_fixture: SourceRef,
    pub hidden_tests: Vec<String>,
    pub unknown_dependencies: usize,
    pub sources: Vec<SourceRef>,
    pub candidates: BTreeMap<Arm, CandidatePreview>,
}

#[derive(Serialize)]
pub struct CandidatePreview {
    pub error: Option<&'static str>,
    #[serde(flatten)]
    pub evidence: Option<CandidateEvidence>,
}

#[derive(Serialize)]
pub struct CandidateEvidence {
    pub patch_sha256: String,
    pub target: PatchFile,
    pub review_required: bool,
    pub(super) static_review: StaticReview,
    pub observation_error: Option<&'static str>,
    pub review_error: Option<&'static str>,
    pub(super) reported_observation: Option<Observation>,
    pub(super) independent_review: Option<IndependentReview>,
    pub staged_sha256: String,
    pub staged_hidden_sha256: String,
}

pub(super) struct Prepared {
    pub preview: EvaluationPreview,
    pub cases: Vec<CaseSources>,
}

pub(super) struct CaseSources {
    pub baseline: Vec<Source>,
    pub hidden: Source,
    pub replacements: BTreeMap<Arm, Source>,
}

pub(super) fn prepare(
    paths: &ProjectPaths,
    config: &Config,
    suite: &Path,
    image: &str,
) -> Result<Prepared, RunError> {
    if config.security.approval == iroute_core::Approval::Never {
        return Err(RunError::denied(
            "The current policy disallows approving evaluation checks.",
        ));
    }
    if !sandbox::valid_image_id(image) {
        return Err(RunError::invalid(
            "invalid_sandbox_image",
            "Specify a trusted local Docker image by its full sha256 image ID.",
        ));
    }
    let (suite_ref, bytes) = artifact(paths, config, suite, 32 * 1024)?;
    let definition: Definition = serde_json::from_slice(&bytes).map_err(|_| invalid_suite())?;
    if definition.schema_version != 1 || !(1..=MAX_CASES).contains(&definition.cases.len()) {
        return Err(invalid_suite());
    }
    let head = git_head(paths, &paths.root)?.ok_or_else(|| {
        RunError::invalid("missing_base_commit", "Evaluation requires a Git commit.")
    })?;
    let mut ids = BTreeSet::new();
    let mut exclude = BTreeSet::from([suite_ref.path.clone()]);
    for case in &definition.cases {
        if !is_identifier(&case.id)
            || !ids.insert(&case.id)
            || case.candidates.is_empty()
            || case.target == HIDDEN_TEST_PATH
            || !case.target.ends_with(".rs")
            || case.hidden_tests.is_empty()
            || case.hidden_tests.len() > 8
            || case
                .hidden_tests
                .iter()
                .any(|test| !review::valid_text(test, 100))
            || case.hidden_tests.iter().collect::<BTreeSet<_>>().len() != case.hidden_tests.len()
        {
            return Err(invalid_suite());
        }
        for path in std::iter::once(&case.hidden_fixture)
            .chain(case.candidates.values().map(|candidate| &candidate.patch))
        {
            let name = relative_path(&paths.root, path)
                .and_then(|path| path.to_str().map(str::to_owned))
                .ok_or_else(invalid_suite)?;
            exclude.insert(name);
        }
    }
    let mut previews = Vec::new();
    let mut cases = Vec::new();
    let mut checks = 0;
    for case in definition.cases {
        let (plan, scoped, plan_sha256) =
            coding::load_checked_target(paths, config, None, Some(&case.target))?;
        if plan.baseline.head.as_deref() != Some(&head)
            || !plan.task.scope.write_paths.contains(&case.target)
        {
            return Err(RunError::denied(
                "Evaluation needs a current plan authorizing the target.",
            ));
        }
        let (baseline, _) = cargo_test::collect_sources_except(paths, &scoped, true, |name| {
            exclude.contains(name)
        })?;
        if baseline
            .iter()
            .any(|source| source.reference.path.eq_ignore_ascii_case(HIDDEN_TEST_PATH))
        {
            return Err(RunError::denied(
                "The reserved evaluation test target already exists in the snapshot.",
            ));
        }
        let source = baseline
            .iter()
            .find(|source| source.reference.path == case.target)
            .ok_or_else(|| {
                RunError::denied("The target must be in the scoped Git-tracked Rust snapshot.")
            })?;
        if plan
            .verification_paths
            .iter()
            .any(|path| !baseline.iter().any(|source| &source.reference.path == path))
            || !plan
                .context
                .ranges
                .iter()
                .any(|range| range.path == case.target && range.sha256 == source.reference.sha256)
        {
            return Err(RunError::denied(
                "The snapshot omits approved source or verification context.",
            ));
        }
        let (hidden_fixture, hidden_bytes) =
            artifact(paths, config, &case.hidden_fixture, 32 * 1024)?;
        if !std::str::from_utf8(&hidden_bytes)
            .is_ok_and(|text| !text.trim().is_empty() && !likely_secret(text))
        {
            return Err(invalid_suite());
        }
        let hidden = Source {
            reference: SourceRef {
                path: HIDDEN_TEST_PATH.into(),
                sha256: hidden_fixture.sha256.clone(),
            },
            bytes: hidden_bytes,
        };
        let sources: Vec<_> = baseline
            .iter()
            .map(|source| source.reference.clone())
            .collect();
        let baseline_sha256 = json_digest(&sources)?;
        let baseline_hidden_sha256 = snapshot_with(&sources, None, Some(&hidden.reference))?;
        let total_bytes = baseline
            .iter()
            .map(|source| source.bytes.len())
            .sum::<usize>()
            + hidden.bytes.len();
        if total_bytes > cargo_test::MAX_SOURCE_BYTES
            || sources.len() as u64 >= config.context.max_input_files.min(512)
        {
            return Err(RunError::budget(
                "The fixture would exceed the sandbox snapshot limits.",
            ));
        }
        let mut candidates = BTreeMap::new();
        let mut replacements = BTreeMap::new();
        for (arm, candidate) in case.candidates {
            let supplied = prepare_coding_diff(
                paths,
                &scoped,
                &candidate.patch,
                &config.security,
                std::slice::from_ref(&case.target),
            );
            let (mut manifest, replacement) = match supplied {
                Ok(supplied) => supplied,
                Err(error) => {
                    candidates.insert(
                        arm,
                        CandidatePreview {
                            error: Some(error.code),
                            evidence: None,
                        },
                    );
                    continue;
                }
            };
            let target = manifest.files.pop().ok_or_else(invalid_suite)?;
            if target.before_sha256 != source.reference.sha256 {
                return Err(stale_evaluation());
            }
            if total_bytes - source.bytes.len() + replacement.len() > cargo_test::MAX_SOURCE_BYTES {
                candidates.insert(
                    arm,
                    CandidatePreview {
                        error: Some("budget_exceeded"),
                        evidence: None,
                    },
                );
                continue;
            }
            let patch_sha256 = digest(manifest.diff.as_bytes());
            let before = std::str::from_utf8(&source.bytes).map_err(|_| invalid_suite())?;
            let static_review = review::inspect(before, &replacement)?;
            let review_required = case.require_review
                || plan.task.verification.level == "full"
                || static_review.public_surface != "unchanged";
            let review_error = candidate
                .review
                .as_ref()
                .and_then(|review| review.validate(&patch_sha256, &replacement).err())
                .map(|error| error.code);
            let independent_review = candidate.review.filter(|_| review_error.is_none());
            let observation_error = candidate
                .observation
                .as_ref()
                .filter(|observation| !observation.bound_to(&baseline_sha256, &patch_sha256))
                .map(|_| "unbound_observation");
            let reported_observation = candidate
                .observation
                .filter(|_| observation_error.is_none());
            let after = SourceRef {
                path: case.target.clone(),
                sha256: target.after_sha256.clone(),
            };
            let staged_sha256 = snapshot_with(&sources, Some(&after), None)?;
            let staged_hidden_sha256 =
                snapshot_with(&sources, Some(&after), Some(&hidden.reference))?;
            replacements.insert(
                arm,
                Source {
                    reference: after,
                    bytes: replacement.into_bytes(),
                },
            );
            candidates.insert(
                arm,
                CandidatePreview {
                    error: None,
                    evidence: Some(CandidateEvidence {
                        patch_sha256,
                        target,
                        static_review,
                        review_required,
                        independent_review,
                        review_error,
                        reported_observation,
                        observation_error,
                        staged_sha256,
                        staged_hidden_sha256,
                    }),
                },
            );
        }
        checks += 2 + 2 * replacements.len() as u64;
        previews.push(CasePreview {
            id: case.id,
            goal: plan.task.goal,
            target: case.target,
            verification_level: plan.task.verification.level,
            risk: plan.task.risk,
            plan_id: plan.task.task_id,
            plan_sha256,
            baseline_sha256,
            baseline_hidden_sha256,
            hidden_fixture,
            hidden_tests: case.hidden_tests,
            unknown_dependencies: plan.unknown_dependencies,
            sources,
            candidates,
        });
        cases.push(CaseSources {
            baseline,
            hidden,
            replacements,
        });
    }
    if git_head(paths, &paths.root)?.as_ref() != Some(&head) {
        return Err(stale_evaluation());
    }
    let timeout_seconds = (config.budget.max_wall_time_seconds / checks).min(120);
    if timeout_seconds == 0 {
        return Err(RunError::budget(
            "The evaluation needs time for all planned sandbox checks.",
        ));
    }
    let mut preview = EvaluationPreview {
        base_commit: head,
        image: image.into(),
        timeout_seconds,
        public_command: EVAL_PUBLIC_ARGS,
        hidden_command: EVAL_HIDDEN_ARGS,
        cases: previews,
        approval_sha256: String::new(),
    };
    preview.approval_sha256 = json_digest(&(
        "coding-evaluation-v1",
        suite_ref,
        &preview,
        &config.security,
        &config.budget,
    ))?;
    Ok(Prepared { preview, cases })
}

fn snapshot_with(
    baseline: &[SourceRef],
    replace: Option<&SourceRef>,
    extra: Option<&SourceRef>,
) -> Result<String, RunError> {
    let mut files: Vec<_> = baseline
        .iter()
        .map(|source| {
            replace
                .filter(|target| target.path == source.path)
                .unwrap_or(source)
        })
        .chain(extra)
        .collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    json_digest(&files)
}

fn artifact(
    paths: &ProjectPaths,
    config: &Config,
    path: &Path,
    limit: u64,
) -> Result<(SourceRef, Vec<u8>), RunError> {
    snapshot_file(paths, &config.security, path, limit)?.ok_or_else(|| {
        RunError::denied("Evaluation inputs must be regular files permitted by project policy.")
    })
}

fn invalid_suite() -> RunError {
    RunError::invalid(
        "invalid_coding_suite",
        "Provide a version 1 evaluation suite with valid cases and hidden tests.",
    )
}

pub(super) fn stale_evaluation() -> RunError {
    RunError::recovery(
        "stale_evaluation",
        "The plans, sources, fixtures or policy changed. Review a new evaluation preview.",
    )
}
