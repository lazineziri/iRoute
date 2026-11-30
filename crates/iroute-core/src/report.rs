use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Effort, Position, Profile};

pub const DRAFT_TASK: &str = "draft";
pub const REPORT_TASK: &str = "report";
pub const PATCH_TASK: &str = "apply-patch";
pub const REVIEW_TASK: &str = "model-review";
pub const MAX_REPORT_BYTES: usize = 16 * 1024;
const MAX_QUOTE_BYTES: usize = 512;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceRef {
    pub path: String,
    pub sha256: String,
}

#[derive(Deserialize, Serialize)]
pub struct TaskPlan {
    pub schema_version: u8,
    pub id: String,
    pub project_id: String,
    pub goal: String,
    pub source_digest: String,
    pub profile: Profile,
    pub effort: Effort,
    pub required_artifacts: [String; 1],
    pub tasks: Vec<PlanTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<RepositoryScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<PatchManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_test: Option<CargoTestManifest>,
}

pub const CARGO_TEST_STEP: &str = "cargo-test";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CargoTestManifest {
    pub image: String,
    pub snapshot_sha256: String,
    pub timeout_seconds: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PatchManifest {
    pub diff: String,
    pub files: Vec<PatchFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding_verification: Option<CodingVerification>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodingVerification {
    pub coding_plan_id: String,
    pub coding_plan_sha256: String,
    pub image: String,
    pub baseline_run_id: String,
    pub baseline_snapshot_sha256: String,
    pub baseline_exit_code: i32,
    pub staged_run_id: String,
    pub staged_snapshot_sha256: String,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PatchFile {
    pub path: String,
    pub before_sha256: String,
    pub after_sha256: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewFocus {
    Security,
    Quality,
    Architecture,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RepositoryScope {
    pub path: String,
    pub focus: ReviewFocus,
    pub tracked_files: usize,
    pub selected_files: usize,
    pub excerpted_files: usize,
}

#[derive(Serialize)]
pub struct RepositoryPreview {
    pub scope: Option<String>,
    pub focus: ReviewFocus,
    pub tracked_files: usize,
    pub selected_files: usize,
    pub omitted_files: usize,
    pub excerpted_files: usize,
    pub files: Vec<SourceRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ranges: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batches: Option<usize>,
}

#[derive(Deserialize, Serialize)]
pub struct PlanTask {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub dependencies: Vec<String>,
    pub preferred_slot: Option<String>,
    pub complexity: u8,
    pub risk: String,
    pub capabilities: Vec<String>,
    pub inputs: Vec<SourceRef>,
    pub outputs: Vec<String>,
    pub acceptance: Vec<String>,
    pub requires_approval: bool,
}

pub fn report_tasks(
    sources: Vec<SourceRef>,
    report_name: String,
    position: Position,
    native: bool,
    review: Option<Position>,
) -> Vec<PlanTask> {
    let mut tasks = vec![
        PlanTask {
            id: DRAFT_TASK.into(),
            title: if native {
                "Inspect input and draft its summary"
            } else {
                "Draft a structured answer"
            }
            .into(),
            kind: if native { "tool" } else { "reasoning" }.into(),
            dependencies: vec![],
            preferred_slot: (!native).then(|| position.name().into()),
            complexity: 1,
            risk: "low".into(),
            capabilities: if native {
                vec![]
            } else {
                vec!["structured_output".into()]
            },
            inputs: sources,
            outputs: vec![],
            acceptance: vec!["Valid JSON draft with a summary and substantive points".into()],
            requires_approval: false,
        },
        PlanTask {
            id: REPORT_TASK.into(),
            title: "Verify and persist the final report".into(),
            kind: "report".into(),
            dependencies: vec![
                if review.is_some() {
                    REVIEW_TASK
                } else {
                    DRAFT_TASK
                }
                .into(),
            ],
            preferred_slot: None,
            complexity: 1,
            risk: "low".into(),
            capabilities: vec![],
            inputs: vec![],
            outputs: vec![report_name],
            acceptance: vec![
                "Verify evidence against the supplied source when present".into(),
                "Persist a final report and record its hash".into(),
            ],
            requires_approval: false,
        },
    ];
    if let Some(position) = review {
        tasks.insert(
            1,
            PlanTask {
                id: REVIEW_TASK.into(),
                title: "Review draft coverage and grounding".into(),
                kind: "verify".into(),
                dependencies: vec![DRAFT_TASK.into()],
                preferred_slot: Some(position.name().into()),
                complexity: 2,
                risk: "low".into(),
                capabilities: vec!["structured_output".into()],
                inputs: vec![],
                outputs: vec![],
                acceptance: vec![
                    "Structured acceptance decision after reviewing the verified draft".into(),
                ],
                requires_approval: false,
            },
        );
    }
    tasks
}

pub fn draft_schema(source_required: bool) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "points", "evidence"],
        "properties": {
            "summary": {"type": "string", "minLength": 1, "maxLength": 2048},
            "points": {
                "type": "array", "minItems": 1, "maxItems": 8,
                "items": {"type": "string", "minLength": 1, "maxLength": 1024}
            },
            "evidence": {
                "type": "array", "minItems": usize::from(source_required),
                "maxItems": if source_required { 8 } else { 0 },
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["line", "quote"],
                    "properties": {
                        "line": {"type": "integer", "minimum": 1},
                        "quote": {"type": "string", "minLength": 1, "maxLength": 512}
                    }
                }
            }
        }
    })
}

pub fn repository_draft_schema(citable_lines: &[usize]) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["summary", "findings"],
        "properties": {
            "summary": {"type": "string", "minLength": 1, "maxLength": 2048},
            "findings": {
                "type": "array", "minItems": 1, "maxItems": 8,
                "items": {
                    "type": "object", "additionalProperties": false,
                    "required": ["point", "line"],
                    "properties": {
                        "point": {"type": "string", "minLength": 1, "maxLength": 1024},
                        "line": {"type": "integer", "enum": citable_lines}
                    }
                }
            }
        }
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    summary: String,
    points: Vec<String>,
    evidence: Vec<Evidence>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryDraft {
    summary: String,
    findings: Vec<RepositoryFinding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepositoryFinding {
    point: String,
    line: usize,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub line: usize,
    pub quote: String,
}

#[derive(Serialize)]
#[serde(transparent)]
pub struct VerifiedDraft(Draft);

impl VerifiedDraft {
    pub fn check(candidate: &str, source: Option<&str>) -> Result<Self, &'static str> {
        if candidate.len() > MAX_REPORT_BYTES {
            return Err("The report draft exceeded the verification size limit.");
        }
        let draft: Draft = serde_json::from_str(candidate)
            .map_err(|_| "The model did not return a valid JSON report draft.")?;
        Self::check_draft(draft, source)
    }

    pub fn check_repository(candidate: &str, source: &str) -> Result<Self, &'static str> {
        if candidate.len() > MAX_REPORT_BYTES {
            return Err("The report draft exceeded the verification size limit.");
        }
        let candidate: RepositoryDraft = serde_json::from_str(candidate)
            .map_err(|_| "Every repository finding needs a point and a source line.")?;
        let mut points = Vec::new();
        let mut evidence = Vec::new();
        for finding in candidate.findings {
            let line = finding
                .line
                .checked_sub(1)
                .and_then(|index| source.lines().nth(index))
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .ok_or("A repository finding cites a missing or blank source line.")?;
            let mut end = line.len().min(MAX_QUOTE_BYTES);
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            points.push(finding.point);
            evidence.push(Evidence {
                line: finding.line,
                quote: line[..end].to_owned(),
            });
        }
        Self::check_draft(
            Draft {
                summary: candidate.summary,
                points,
                evidence,
            },
            Some(source),
        )
    }

    fn check_draft(draft: Draft, source: Option<&str>) -> Result<Self, &'static str> {
        if !valid_text(&draft.summary, 2048)
            || !(1..=8).contains(&draft.points.len())
            || draft.points.iter().any(|point| !valid_text(point, 1024))
        {
            return Err("The report needs a nonempty summary and one to eight nonempty points.");
        }
        match source {
            Some(source) => {
                if !(1..=8).contains(&draft.evidence.len()) {
                    return Err("The report needs evidence from the supplied input.");
                }
                for evidence in &draft.evidence {
                    let matching_line = evidence
                        .line
                        .checked_sub(1)
                        .and_then(|index| source.lines().nth(index))
                        .is_some_and(|line| line.contains(&evidence.quote));
                    if !valid_text(&evidence.quote, MAX_QUOTE_BYTES) || !matching_line {
                        return Err("A report quotation does not match its cited input line.");
                    }
                }
            }
            None if !draft.evidence.is_empty() => {
                return Err("The report cited evidence without an input file.");
            }
            None => {}
        }
        Ok(Self(draft))
    }

    pub fn summary(&self) -> &str {
        &self.0.summary
    }

    pub fn points(&self) -> &[String] {
        &self.0.points
    }

    pub fn evidence(&self) -> &[Evidence] {
        &self.0.evidence
    }

    pub fn verification(&self) -> Verification {
        let mut checks = vec!["Structured draft with a nonempty summary and points".into()];
        if !self.0.evidence.is_empty() {
            checks.push("All quoted excerpts match the cited input lines".into());
        }
        Verification {
            passed: true,
            checks,
            limitations: vec![
                "Factual accuracy and completeness of coverage require human review.".into(),
            ],
        }
    }
}

fn valid_text(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes
        && !value.trim().is_empty()
        && !value
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\t' | '\r'))
}

#[derive(Deserialize, Serialize)]
pub struct Verification {
    pub passed: bool,
    pub checks: Vec<String>,
    pub limitations: Vec<String>,
}

#[derive(Deserialize, Serialize)]
pub struct TaskResult {
    pub schema_version: u8,
    pub run_id: String,
    pub task_id: String,
    pub status: String,
    pub artifacts: Vec<String>,
    pub verification: Verification,
    pub executor: ModelExecutor,
    pub usage: Usage,
    pub attempts: u8,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheHit>,
}

#[derive(Deserialize, Serialize)]
pub struct CacheHit {
    pub key: String,
    pub origin_run_id: String,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ModelExecutor {
    pub kind: String,
    pub slot: String,
    pub provider: String,
    pub model: String,
}

#[derive(Deserialize, Serialize)]
pub struct ModelReview {
    pub accepted: bool,
    pub executor: ModelExecutor,
    pub usage: Usage,
}

#[derive(Deserialize, Serialize)]
pub struct Usage {
    pub source: String,
    pub billing_kind: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_source: Option<String>,
}

impl Usage {
    pub fn subscription(input_tokens: Option<u64>, output_tokens: Option<u64>) -> Self {
        Self {
            billing_kind: "subscription".into(),
            ..Self::local(input_tokens, output_tokens)
        }
    }

    pub fn api(
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        estimated_cost: Option<f64>,
    ) -> Self {
        Self {
            source: if input_tokens.is_some() && output_tokens.is_some() {
                "observed"
            } else {
                "unknown"
            }
            .into(),
            billing_kind: "api".into(),
            input_tokens,
            output_tokens,
            cost_usd: estimated_cost,
            cost_source: estimated_cost.map(|_| "estimated".into()),
        }
    }

    pub fn local(input_tokens: Option<u64>, output_tokens: Option<u64>) -> Self {
        Self {
            source: if input_tokens.is_some() && output_tokens.is_some() {
                "observed"
            } else {
                "unknown"
            }
            .into(),
            billing_kind: "local".into(),
            input_tokens,
            output_tokens,
            cost_usd: None,
            cost_source: None,
        }
    }
}
