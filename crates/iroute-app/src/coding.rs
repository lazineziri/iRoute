mod context;

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use iroute_core::{Approval, Config, Effort, Sandbox};
use iroute_storage::{RepositoryIndex, Store};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution::{
        RunError, json_digest, likely_secret, project_state_path, root_name, validate_goal,
    },
    execution_files::{digest, ensure_state_directory, relative_path, scoped_path, snapshot_file},
    impact::{self, Direction, ImpactEdge, ImpactNode, Relation},
    repository::safe_source_name,
    repository_index::{MAX_FILE_BYTES, scan},
};
pub(crate) use context::Excerpt;
use context::{ContextManifest, compile};

const PLAN_KIND: &str = "coding_plan";

pub struct ContextRequest<'a> {
    pub target: &'a str,
    pub read_scope: &'a [PathBuf],
    pub impact_depth: u8,
    pub max_context_tokens: Option<u64>,
}

pub struct PlanRequest<'a> {
    pub goal: &'a str,
    pub context: ContextRequest<'a>,
    pub write_scope: &'a [PathBuf],
    pub read_only: bool,
    pub save: bool,
}

#[derive(Serialize)]
pub struct Explanation {
    pub target: ImpactNode,
    pub context: ContextManifest,
    pub links: Vec<ImpactEdge>,
    pub excerpts: Vec<Excerpt>,
    pub unknown_dependencies: usize,
    pub coverage: Vec<&'static str>,
}

#[derive(Deserialize, Serialize)]
pub struct CodingPlan {
    kind: String,
    pub task: CodingTask,
    pub context: ContextManifest,
    pub baseline: Baseline,
    pub verification_paths: Vec<String>,
    pub steps: Vec<Step>,
    pub unknown_dependencies: usize,
    policy_sha256: String,
}

#[derive(Deserialize, Serialize)]
pub struct CodingTask {
    schema_version: u8,
    pub task_id: String,
    pub goal: String,
    pub root_revision: String,
    pub target: CodingTarget,
    pub scope: Scope,
    pub risk: String,
    dependencies: Vec<String>,
    preferred_slot: String,
    effort: Effort,
    pub verification: Verification,
    permissions: Permissions,
}

#[derive(Deserialize, Serialize)]
pub struct CodingTarget {
    pub path: String,
    pub symbol: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Scope {
    pub read_paths: Vec<String>,
    pub write_paths: Vec<String>,
    excluded_paths: Vec<String>,
}

#[derive(Deserialize, Serialize)]
pub struct Verification {
    pub level: String,
    pub expected_checks: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Permissions {
    require_edit_approval: bool,
    require_command_approval: bool,
}

#[derive(Deserialize, Serialize)]
pub struct Baseline {
    pub head: Option<String>,
    pub dirty: bool,
    pub checks: String,
}

#[derive(Deserialize, Serialize)]
pub struct Step {
    id: String,
    pub title: String,
    dependencies: Vec<String>,
}

#[derive(Serialize)]
pub struct PlanCheck {
    pub plan_id: String,
    pub target: String,
    pub state: &'static str,
    pub root_revision: String,
}

pub fn explain(
    paths: &ProjectPaths,
    config: &Config,
    request: ContextRequest<'_>,
) -> Result<Explanation, RunError> {
    let effective = narrow_config(paths, config, request.read_scope)?;
    let analysis = impact::collect(
        paths,
        &effective,
        request.target,
        Direction::Both,
        request.impact_depth,
        None,
    )?;
    let compiled = compile(
        paths,
        &effective,
        &analysis,
        &[],
        request.max_context_tokens,
    )?;
    let report = analysis.report;
    let links = report
        .incoming
        .into_iter()
        .chain(report.outgoing)
        .filter(|edge| {
            compiled.manifest.ranges.iter().any(|range| {
                range.path == edge.evidence.path
                    && (range.start_line..=range.end_line).contains(&edge.evidence.line())
            }) && compiled
                .manifest
                .ranges
                .iter()
                .any(|range| range.path == edge.to.path)
        })
        .take(32)
        .collect();
    Ok(Explanation {
        target: report.target,
        context: compiled.manifest,
        links,
        excerpts: compiled.excerpts,
        unknown_dependencies: report.unknown.len(),
        coverage: report.coverage,
    })
}

pub fn plan(
    paths: &ProjectPaths,
    config: &Config,
    request: PlanRequest<'_>,
) -> Result<CodingPlan, RunError> {
    let goal = validate_goal(request.goal)?;
    if likely_secret(goal) {
        return Err(RunError::denied(
            "The coding goal contains a protected credential marker.",
        ));
    }
    let effective = narrow_config(paths, config, request.context.read_scope)?;
    let analysis = impact::collect(
        paths,
        &effective,
        request.context.target,
        Direction::Both,
        request.context.impact_depth,
        None,
    )?;
    let report = &analysis.report;
    let write_paths = proposed_writes(
        paths,
        &effective,
        &analysis.index,
        &report.target.path,
        &request,
    )?;
    let compiled = compile(
        paths,
        &effective,
        &analysis,
        &write_paths,
        request.context.max_context_tokens,
    )?;
    let read_paths: BTreeSet<_> = compiled
        .manifest
        .ranges
        .iter()
        .map(|range| range.path.clone())
        .collect();
    let mut verification_paths = BTreeSet::from([report.target.path.clone()]);
    verification_paths.extend(write_paths.iter().cloned());
    verification_paths.extend(
        report
            .incoming
            .iter()
            .filter(|edge| edge.relation == Relation::Tests && read_paths.contains(&edge.from.path))
            .map(|edge| edge.from.path.clone()),
    );
    let public_contract = report.target.kind == "interface"
        || report
            .incoming
            .iter()
            .any(|edge| matches!(edge.relation, Relation::Implements | Relation::Extends));
    let cross_module = report
        .incoming
        .iter()
        .chain(&report.outgoing)
        .any(|edge| edge.from.path != edge.to.path);
    let risk = if public_contract {
        "public-contract"
    } else if !report.unknown.is_empty() || compiled.manifest.truncated {
        "unknown"
    } else if cross_module {
        "cross-module"
    } else if !report.incoming.is_empty() {
        "module"
    } else {
        "local"
    };
    let changes_allowed = !write_paths.is_empty();
    let plan = CodingPlan {
        kind: PLAN_KIND.into(),
        task: CodingTask {
            schema_version: 1,
            task_id: format!("code-plan-{}", Uuid::new_v4()),
            goal: goal.into(),
            root_revision: analysis.index.fingerprint,
            target: CodingTarget {
                path: report.target.path.clone(),
                symbol: report.target.line.map(|_| report.target.name.clone()),
            },
            scope: Scope {
                read_paths: read_paths.into_iter().collect(),
                write_paths,
                excluded_paths: Vec::new(),
            },
            risk: risk.into(),
            dependencies: Vec::new(),
            preferred_slot: if changes_allowed { "executor" } else { "scout" }.into(),
            effort: effective.execution.effort,
            verification: verification(risk, changes_allowed),
            permissions: Permissions {
                require_edit_approval: changes_allowed,
                require_command_approval: true,
            },
        },
        context: compiled.manifest,
        baseline: Baseline {
            head: analysis.index.metadata.head,
            dirty: analysis.index.metadata.dirty,
            checks: "not_run".into(),
        },
        verification_paths: verification_paths.into_iter().collect(),
        steps: steps(changes_allowed),
        unknown_dependencies: report.unknown.len(),
        policy_sha256: policy_digest(&effective)?,
    };
    if request.save {
        save(paths, &effective, &plan)?;
    }
    Ok(plan)
}

pub fn check(
    paths: &ProjectPaths,
    config: &Config,
    id: Option<&str>,
) -> Result<PlanCheck, RunError> {
    let (plan, _, _) = load_checked(paths, config, id)?;
    Ok(PlanCheck {
        plan_id: plan.task.task_id,
        target: plan.task.target.path,
        state: "fresh",
        root_revision: plan.task.root_revision,
    })
}

pub(crate) fn load_checked(
    paths: &ProjectPaths,
    config: &Config,
    id: Option<&str>,
) -> Result<(CodingPlan, Config, String), RunError> {
    load_checked_target(paths, config, id, None)
}

pub(crate) fn load_checked_target(
    paths: &ProjectPaths,
    config: &Config,
    id: Option<&str>,
    target: Option<&str>,
) -> Result<(CodingPlan, Config, String), RunError> {
    let root = root_name(paths)?;
    let state = checked_state(paths)?;
    match state.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(missing_plan()),
        Err(_) => return Err(RunError::io("Could not read the saved coding plan.")),
        Ok(_) => {}
    }
    let (id, checksum, payload) = Store::open_read_only(&state)?
        .coding_plan(&digest(root.as_bytes()), id, target)?
        .ok_or_else(missing_plan)?;
    if digest(payload.as_bytes()) != checksum {
        return Err(RunError::recovery(
            "invalid_plan",
            "The saved coding plan failed its checksum.",
        ));
    }
    let plan: CodingPlan = serde_json::from_str(&payload).map_err(|_| {
        RunError::recovery("invalid_plan", "The saved coding plan format is invalid.")
    })?;
    if plan.kind != PLAN_KIND
        || plan.task.schema_version != 1
        || plan.task.task_id != id
        || plan.context.schema_version != 1
        || plan.context.index_revision != plan.task.root_revision
        || !id
            .strip_prefix("code-plan-")
            .and_then(|suffix| Uuid::parse_str(suffix).ok())
            .is_some_and(|uuid| id == format!("code-plan-{uuid}"))
    {
        return Err(RunError::recovery(
            "invalid_plan",
            "The saved coding plan does not match its record.",
        ));
    }
    let roots: Vec<_> = plan.context.read_roots.iter().map(PathBuf::from).collect();
    let effective = narrow_config(paths, config, &roots).map_err(|_| stale_plan())?;
    revalidate(paths, &effective, &plan)?;
    Ok((plan, effective, checksum))
}

fn save(paths: &ProjectPaths, config: &Config, plan: &CodingPlan) -> Result<(), RunError> {
    revalidate(paths, config, plan)?;
    let state = checked_state(paths)?;
    let directory = state
        .parent()
        .ok_or_else(|| RunError::io("Missing project state directory."))?;
    ensure_state_directory(directory)?;
    let payload = serde_json::to_string(plan)
        .map_err(|_| RunError::io("Could not encode the coding plan."))?;
    let root = root_name(paths)?;
    Store::open(&state)?.save_coding_plan(
        &plan.task.task_id,
        &digest(root.as_bytes()),
        root,
        &digest(payload.as_bytes()),
        &payload,
    )?;
    Ok(())
}

pub(crate) fn revalidate(
    paths: &ProjectPaths,
    config: &Config,
    plan: &CodingPlan,
) -> Result<(), RunError> {
    if policy_digest(config)? != plan.policy_sha256
        || scan(paths, config)?.fingerprint != plan.task.root_revision
    {
        return Err(stale_plan());
    }
    Ok(())
}

pub(crate) fn proposal_excerpts(
    paths: &ProjectPaths,
    config: &Config,
    plan: &CodingPlan,
) -> Result<Vec<Excerpt>, RunError> {
    let mut files = BTreeMap::new();
    let mut excerpts = Vec::with_capacity(plan.context.ranges.len());
    for range in &plan.context.ranges {
        if !files.contains_key(&range.path) {
            let (source, bytes) = snapshot_file(
                paths,
                &config.security,
                Path::new(&range.path),
                MAX_FILE_BYTES,
            )?
            .ok_or_else(stale_plan)?;
            let text = String::from_utf8(bytes).map_err(|_| stale_plan())?;
            if likely_secret(&text) {
                return Err(RunError::denied(
                    "A selected coding source contains a protected credential marker.",
                ));
            }
            files.insert(&range.path, (source.sha256, text));
        }
        let (sha256, source) = &files[&range.path];
        if sha256 != &range.sha256 {
            return Err(stale_plan());
        }
        let (text, end, clipped) =
            context::excerpt(source, range.start_line, range.end_line, range.bytes)
                .ok_or_else(stale_plan)?;
        if clipped || end != range.end_line || text.len() != range.bytes {
            return Err(stale_plan());
        }
        excerpts.push(Excerpt {
            range: range.clone(),
            text,
        });
    }
    Ok(excerpts)
}

fn checked_state(paths: &ProjectPaths) -> Result<PathBuf, RunError> {
    ProjectPaths::config_exists(&paths.project, true)
        .map_err(|_| RunError::denied("The project state directory is not safe to use."))?;
    project_state_path(paths)
}

fn missing_plan() -> RunError {
    RunError::invalid(
        "coding_plan_not_found",
        "Run 'iroute code plan --save' to record a coding plan.",
    )
}

fn stale_plan() -> RunError {
    RunError::recovery(
        "stale_plan",
        "The source snapshot or read policy changed. Create a new coding plan.",
    )
}

fn policy_digest(config: &Config) -> Result<String, RunError> {
    json_digest(&(&config.security, &config.context, config.execution.profile))
}

fn narrow_config(
    paths: &ProjectPaths,
    config: &Config,
    requested: &[PathBuf],
) -> Result<Config, RunError> {
    let normalize = |path: &Path| scope_path(paths, path);
    let ceiling: Vec<_> = config
        .security
        .allowed_paths
        .iter()
        .filter_map(|value| relative_path(&paths.root, Path::new(value)))
        .collect();
    let mut effective = BTreeSet::new();
    if requested.is_empty() {
        effective.extend(ceiling);
    } else {
        for path in requested {
            let path = normalize(path)?;
            let intersection: Vec<_> = ceiling
                .iter()
                .filter_map(|allowed| {
                    if path.starts_with(allowed) {
                        Some(path.clone())
                    } else if allowed.starts_with(&path) {
                        Some(allowed.clone())
                    } else {
                        None
                    }
                })
                .collect();
            if intersection.is_empty() {
                return Err(RunError::denied(
                    "A requested read scope is outside the configured path policy.",
                ));
            }
            effective.extend(intersection);
        }
    }
    if effective.is_empty() {
        return Err(RunError::denied(
            "The configured policy allows no project source paths.",
        ));
    }
    let mut next = config.clone();
    next.security.allowed_paths = effective
        .into_iter()
        .map(|path| {
            if path.as_os_str().is_empty() {
                ".".into()
            } else {
                path.to_string_lossy().into_owned()
            }
        })
        .collect();
    Ok(next)
}

fn scope_path(paths: &ProjectPaths, path: &Path) -> Result<PathBuf, RunError> {
    relative_path(&paths.root, path)
        .filter(|path| path.to_str().is_some_and(safe_source_name))
        .ok_or_else(|| RunError::denied("Coding scopes must use safe paths within the project."))
}

fn proposed_writes(
    paths: &ProjectPaths,
    config: &Config,
    index: &RepositoryIndex,
    target: &str,
    request: &PlanRequest<'_>,
) -> Result<Vec<String>, RunError> {
    let read_only = request.read_only
        || config.security.sandbox == Sandbox::ReadOnly
        || config.security.approval == Approval::Never;
    if read_only {
        if !request.write_scope.is_empty() {
            return Err(RunError::denied(
                "The effective policy allows a read-only coding plan.",
            ));
        }
        return Ok(Vec::new());
    }
    if request.write_scope.is_empty() {
        return Ok(vec![target.into()]);
    }
    request
        .write_scope
        .iter()
        .map(|path| {
            let relative = scope_path(paths, path)?;
            let name = relative
                .to_str()
                .ok_or_else(|| RunError::denied("Invalid write-scope path."))?;
            scoped_path(&paths.root, &config.security, &relative)?;
            if !index.files.contains_key(name) {
                return Err(RunError::denied(
                    "Write scopes must name eligible existing files in the read scope.",
                ));
            }
            Ok(name.to_owned())
        })
        .collect::<Result<BTreeSet<_>, _>>()
        .map(|paths| paths.into_iter().collect())
}

fn verification(risk: &str, changes_allowed: bool) -> Verification {
    let (level, checks) = if !changes_allowed {
        (
            "focused",
            vec!["Validate source citations and state unresolved dependencies"],
        )
    } else if matches!(risk, "public-contract" | "unknown") {
        (
            "full",
            vec![
                "Record baseline diagnostics before changes",
                "Run focused and contract checks under approval",
                "Review unresolved consumers and changes against the baseline",
            ],
        )
    } else {
        let level = if risk == "cross-module" {
            "impacted"
        } else {
            "focused"
        };
        (
            level,
            vec![
                "Record baseline diagnostics before changes",
                "Run approved checks for affected paths and compare with baseline",
            ],
        )
    };
    Verification {
        level: level.into(),
        expected_checks: checks.into_iter().map(str::to_owned).collect(),
    }
}

fn steps(changes_allowed: bool) -> Vec<Step> {
    let step = |id: &str, title: &str, dependency: Option<&str>| Step {
        id: id.into(),
        title: title.into(),
        dependencies: dependency.into_iter().map(str::to_owned).collect(),
    };
    if changes_allowed {
        vec![
            step("baseline", "Capture approved baseline checks", None),
            step(
                "propose",
                "Propose a patch within the write scope",
                Some("baseline"),
            ),
            step(
                "verify",
                "Verify approved changes against the baseline",
                Some("propose"),
            ),
        ]
    } else {
        vec![
            step("inspect", "Inspect the bounded source context", None),
            step(
                "verify",
                "Check citations and unresolved dependencies",
                Some("inspect"),
            ),
        ]
    }
}
