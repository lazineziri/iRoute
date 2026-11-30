mod diagnostics;
mod review;
mod suite;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use iroute_core::Config;
use serde::Serialize;
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution_files::{digest, ensure_state_directory, report_bytes_bounded, write_once},
    sandbox::Docker,
};

use self::{
    diagnostics::{Check, CheckStatus, Test},
    suite::{CaseSources, Observation, prepare, stale_evaluation},
};
use super::{
    RunError,
    cargo_test::{SandboxSource, Source},
    json_digest, ms, pretty_json, state_path,
};

pub use suite::{Arm, EvaluationPreview};

const MAX_ARTIFACT_BYTES: u64 = 1024 * 1024;

#[derive(Serialize)]
pub struct EvaluationOutcome {
    pub report: EvaluationReport,
    pub artifact_path: PathBuf,
    pub artifact_sha256: String,
}

#[derive(Serialize)]
pub struct EvaluationReport {
    pub schema_version: u8,
    pub id: String,
    pub project_id: String,
    pub protocol: &'static str,
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub evaluator_version: &'static str,
    pub elapsed_ms: u64,
    pub evaluator_model_calls: u64,
    pub preview: EvaluationPreview,
    pub results: Vec<CaseResult>,
    pub totals: BTreeMap<Arm, Totals>,
}

#[derive(Serialize)]
pub struct CaseResult {
    pub id: String,
    baseline_public: Check,
    baseline_hidden: Check,
    pub candidates: BTreeMap<Arm, CandidateResult>,
    comparisons_against_direct: BTreeMap<Arm, Comparison>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Verified,
    Failed,
    PartiallyVerified,
    NotEvaluated,
}

impl Quality {
    pub fn label(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Failed => "failed",
            Self::PartiallyVerified => "partially verified",
            Self::NotEvaluated => "not evaluated",
        }
    }
}

#[derive(Serialize)]
pub struct CandidateResult {
    pub quality: Quality,
    pub reason: &'static str,
    changed_files: usize,
    public: Option<Check>,
    hidden: Option<Check>,
    required_hidden: BTreeMap<String, Option<Test>>,
    public_delta: Option<TestDelta>,
}

#[derive(Default, Serialize)]
pub struct Totals {
    pub verified: usize,
    pub partial: usize,
    pub failed: usize,
    pub not_evaluated: usize,
}

#[derive(Serialize)]
struct TestDelta {
    new_failures: Vec<String>,
    existing_failures: Vec<String>,
    fixed_failures: Vec<String>,
    lost_tests: Vec<String>,
    new_failure_count: usize,
    existing_failure_count: usize,
    fixed_failure_count: usize,
    lost_test_count: usize,
}

#[derive(Serialize)]
struct Comparison {
    source: &'static str,
    elapsed_ms_delta: Option<i64>,
    model_calls_delta: Option<i64>,
    input_tokens_delta: Option<i64>,
    output_tokens_delta: Option<i64>,
    cost_usd_delta: Option<f64>,
}

pub fn preview(
    paths: &ProjectPaths,
    config: &Config,
    suite: &Path,
    image: &str,
) -> Result<EvaluationPreview, RunError> {
    Ok(prepare(paths, config, suite, image)?.preview)
}

pub fn run(
    paths: &ProjectPaths,
    config: &Config,
    suite: &Path,
    approved: &EvaluationPreview,
    progress: impl Fn(&str),
) -> Result<EvaluationOutcome, RunError> {
    let state = state_path(paths)?;
    let prepared = prepare(paths, config, suite, &approved.image)?;
    if prepared.preview.approval_sha256 != approved.approval_sha256 {
        return Err(stale_evaluation());
    }
    let harness = Harness {
        docker: Docker::open()?,
        approval: &prepared.preview,
        started: Instant::now(),
        wall: Duration::from_secs(config.budget.max_wall_time_seconds),
        progress: &progress,
    };
    harness.docker.inspect_image(&prepared.preview.image)?;
    let mut results = Vec::new();
    let mut totals: BTreeMap<_, Totals> = Arm::ALL
        .into_iter()
        .map(|arm| (arm, Totals::default()))
        .collect();
    for (case, input) in prepared.preview.cases.iter().zip(&prepared.cases) {
        let result = harness.case(case, input)?;
        for (arm, candidate) in &result.candidates {
            let total = totals.get_mut(arm).ok_or_else(stale_evaluation)?;
            match candidate.quality {
                Quality::Verified => total.verified += 1,
                Quality::Failed => total.failed += 1,
                Quality::PartiallyVerified => total.partial += 1,
                Quality::NotEvaluated => total.not_evaluated += 1,
            }
        }
        results.push(result);
    }
    let report = EvaluationReport {
        schema_version: 1,
        id: format!("eval-{}", Uuid::new_v4()),
        project_id: digest(super::root_name(paths)?.as_bytes()),
        protocol: "supplied_rust_patches",
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        evaluator_version: env!("CARGO_PKG_VERSION"),
        elapsed_ms: ms(harness.started.elapsed()),
        evaluator_model_calls: 0,
        preview: prepared.preview,
        results,
        totals,
    };
    let artifacts = state.with_file_name("artifacts");
    let directory = artifacts.join("coding-evaluations");
    let artifact_path = directory.join(format!("{}.json", report.id));
    let bytes = pretty_json(&report)?;
    if bytes.len() as u64 > MAX_ARTIFACT_BYTES {
        return Err(RunError::budget(
            "The evaluation report exceeds the artifact size limit.",
        ));
    }
    let artifact_sha256 = digest(&bytes);
    ensure_state_directory(&artifacts)?;
    ensure_state_directory(&directory)?;
    write_once(&artifact_path, &bytes)?;
    if report_bytes_bounded(&artifact_path, MAX_ARTIFACT_BYTES)?
        .as_deref()
        .map(digest)
        .as_deref()
        != Some(&artifact_sha256)
    {
        return Err(RunError::recovery(
            "evaluation_artifact_conflict",
            "The published evaluation report did not match its fingerprint.",
        ));
    }
    Ok(EvaluationOutcome {
        report,
        artifact_path,
        artifact_sha256,
    })
}

struct Harness<'a, F> {
    docker: Docker,
    approval: &'a EvaluationPreview,
    started: Instant,
    wall: Duration,
    progress: &'a F,
}

impl<F: Fn(&str)> Harness<'_, F> {
    fn case(&self, case: &suite::CasePreview, input: &CaseSources) -> Result<CaseResult, RunError> {
        (self.progress)(&format!("Evaluation {} baseline", case.id));
        let baseline_public = self.check(&input.baseline, None, None, &case.baseline_sha256)?;
        let baseline_hidden = self.check(
            &input.baseline,
            None,
            Some(&input.hidden),
            &case.baseline_hidden_sha256,
        )?;
        let mut candidates = BTreeMap::new();
        for arm in Arm::ALL {
            let result = match case.candidates.get(&arm) {
                None => skipped(Quality::NotEvaluated, "no_candidate"),
                Some(candidate) => {
                    if let Some(evidence) = &candidate.evidence {
                        (self.progress)(&format!("Evaluation {} {}", case.id, arm.label()));
                        let replacement =
                            input.replacements.get(&arm).ok_or_else(stale_evaluation)?;
                        let public = self.check(
                            &input.baseline,
                            Some(replacement),
                            None,
                            &evidence.staged_sha256,
                        )?;
                        let hidden = self.check(
                            &input.baseline,
                            Some(replacement),
                            Some(&input.hidden),
                            &evidence.staged_hidden_sha256,
                        )?;
                        grade(
                            case,
                            evidence,
                            &baseline_public,
                            &baseline_hidden,
                            public,
                            hidden,
                        )
                    } else {
                        skipped(
                            Quality::Failed,
                            candidate.error.unwrap_or("invalid_candidate"),
                        )
                    }
                }
            };
            candidates.insert(arm, result);
        }
        let mut comparisons = BTreeMap::new();
        let observation = |arm| {
            case.candidates
                .get(&arm)?
                .evidence
                .as_ref()?
                .reported_observation
                .as_ref()
        };
        if candidates[&Arm::Direct].quality == Quality::Verified
            && let Some(direct) = observation(Arm::Direct)
        {
            for arm in [Arm::Routed, Arm::CodingEngine] {
                if candidates[&arm].quality == Quality::Verified
                    && let Some(comparison) =
                        observation(arm).and_then(|other| compare(direct, other))
                {
                    comparisons.insert(arm, comparison);
                }
            }
        }
        Ok(CaseResult {
            id: case.id.clone(),
            baseline_public,
            baseline_hidden,
            candidates,
            comparisons_against_direct: comparisons,
        })
    }

    fn check(
        &self,
        baseline: &[Source],
        replacement: Option<&Source>,
        hidden: Option<&Source>,
        approved_sha256: &str,
    ) -> Result<Check, RunError> {
        let args = if hidden.is_some() {
            self.approval.hidden_command
        } else {
            self.approval.public_command
        };
        let started = Instant::now();
        let remaining = self.wall.saturating_sub(self.started.elapsed()).as_secs();
        if remaining == 0 {
            return Ok(Check::unavailable(
                args,
                approved_sha256.into(),
                0,
                "evaluation_deadline",
            ));
        }
        let mut sources: Vec<_> = baseline
            .iter()
            .map(|source| {
                replacement
                    .filter(|file| file.reference.path == source.reference.path)
                    .unwrap_or(source)
            })
            .chain(hidden)
            .cloned()
            .collect();
        sources.sort_by(|left, right| left.reference.path.cmp(&right.reference.path));
        let file_refs: Vec<_> = sources.iter().map(|source| &source.reference).collect();
        if json_digest(&file_refs)? != approved_sha256 {
            return Err(stale_evaluation());
        }
        let stage = SandboxSource::new(&sources)?;
        match self.docker.cargo(
            &self.approval.image,
            &stage.path,
            &format!("iroute-eval-{}", Uuid::new_v4()),
            self.approval.timeout_seconds.min(remaining),
            args,
            &|| self.started.elapsed() >= self.wall,
        ) {
            Ok(streams) => Ok(Check::observe(
                args,
                approved_sha256.into(),
                ms(started.elapsed()),
                streams,
            )),
            Err(error) => {
                let reason = if self.started.elapsed() >= self.wall {
                    "evaluation_deadline"
                } else {
                    error.code
                };
                Ok(Check::unavailable(
                    args,
                    approved_sha256.into(),
                    ms(started.elapsed()),
                    reason,
                ))
            }
        }
    }
}

fn grade(
    case: &suite::CasePreview,
    evidence: &suite::CandidateEvidence,
    baseline_public: &Check,
    baseline_hidden: &Check,
    public: Check,
    hidden: Check,
) -> CandidateResult {
    use Quality::*;
    let required_hidden: BTreeMap<_, _> = case
        .hidden_tests
        .iter()
        .map(|name| (name.clone(), hidden.tests.get(name).copied()))
        .collect();
    let delta = compare_tests(baseline_public, &public);
    let (quality, reason) = if public.status == CheckStatus::BuildFailed {
        (Failed, "candidate_build_failed")
    } else if delta
        .as_ref()
        .is_some_and(|delta| delta.new_failure_count > 0)
    {
        (Failed, "new_public_regression")
    } else if delta
        .as_ref()
        .is_some_and(|delta| delta.lost_test_count > 0)
    {
        (Failed, "public_test_coverage_lost")
    } else if hidden.status == CheckStatus::Completed && hidden.failed_count > 0 {
        (Failed, "hidden_test_failed")
    } else if hidden.status == CheckStatus::BuildFailed
        && baseline_hidden.status == CheckStatus::Completed
    {
        (Failed, "hidden_contract_build_failed")
    } else if evidence
        .independent_review
        .as_ref()
        .is_some_and(|review| !review.approved)
    {
        (Failed, "review_requested_changes")
    } else if delta.is_none() {
        (PartiallyVerified, "public_checks_incomplete")
    } else if baseline_hidden.status != CheckStatus::Completed
        || case.hidden_tests.iter().any(|name| {
            !matches!(
                baseline_hidden.tests.get(name),
                Some(Test::Passed | Test::Failed)
            )
        })
        || hidden.status != CheckStatus::Completed
        || required_hidden
            .values()
            .any(|test| *test != Some(Test::Passed))
    {
        (PartiallyVerified, "hidden_checks_incomplete")
    } else if evidence.review_required && evidence.independent_review.is_none() {
        (PartiallyVerified, "independent_review_required")
    } else {
        (Verified, "required_checks_passed")
    };
    CandidateResult {
        quality,
        reason,
        changed_files: 1,
        public: Some(public),
        hidden: Some(hidden),
        required_hidden,
        public_delta: delta,
    }
}

fn skipped(quality: Quality, reason: &'static str) -> CandidateResult {
    CandidateResult {
        quality,
        reason,
        changed_files: 0,
        public: None,
        hidden: None,
        required_hidden: BTreeMap::new(),
        public_delta: None,
    }
}

fn compare_tests(before: &Check, after: &Check) -> Option<TestDelta> {
    if before.status != CheckStatus::Completed
        || !matches!(after.status, CheckStatus::Completed | CheckStatus::NoTests)
    {
        return None;
    }
    let mut new = Vec::new();
    let mut existing = Vec::new();
    let mut fixed = Vec::new();
    let mut lost = Vec::new();
    for (name, test) in &after.tests {
        if *test == Test::Failed {
            if before.tests.get(name) == Some(&Test::Failed) {
                existing.push(name);
            } else {
                new.push(name);
            }
        }
    }
    for (name, &test) in &before.tests {
        if test != Test::Ignored && matches!(after.tests.get(name), Some(Test::Ignored) | None) {
            lost.push(name);
        } else if test == Test::Failed && after.tests.get(name) == Some(&Test::Passed) {
            fixed.push(name);
        }
    }
    let names = |tests: &[&String]| tests.iter().take(10).map(|name| (*name).clone()).collect();
    Some(TestDelta {
        new_failure_count: new.len(),
        existing_failure_count: existing.len(),
        fixed_failure_count: fixed.len(),
        lost_test_count: lost.len(),
        new_failures: names(&new),
        existing_failures: names(&existing),
        fixed_failures: names(&fixed),
        lost_tests: names(&lost),
    })
}

fn compare(direct: &Observation, other: &Observation) -> Option<Comparison> {
    if direct.model_revision != other.model_revision || direct.conditions != other.conditions {
        return None;
    }
    let delta = |baseline: Option<u64>, measured: Option<u64>| {
        i64::try_from(measured? as i128 - baseline? as i128).ok()
    };
    let comparison = Comparison {
        source: "reported_observations",
        elapsed_ms_delta: delta(direct.elapsed_ms, other.elapsed_ms),
        model_calls_delta: delta(direct.model_calls, other.model_calls),
        input_tokens_delta: delta(direct.input_tokens, other.input_tokens),
        output_tokens_delta: delta(direct.output_tokens, other.output_tokens),
        cost_usd_delta: direct.cost_usd.zip(other.cost_usd).map(|(a, b)| b - a),
    };
    (comparison.elapsed_ms_delta.is_some()
        || comparison.model_calls_delta.is_some()
        || comparison.input_tokens_delta.is_some()
        || comparison.output_tokens_delta.is_some()
        || comparison.cost_usd_delta.is_some())
    .then_some(comparison)
}
