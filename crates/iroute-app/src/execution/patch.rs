use std::{collections::BTreeSet, iter::Peekable, path::Path, str::SplitTerminator};

use iroute_core::{
    Approval, Config, Sandbox,
    report::{PATCH_TASK, PatchFile, PatchManifest, PlanTask, REPORT_TASK, SourceRef, TaskPlan},
};
use iroute_storage::Store;
use serde::Serialize;

use super::{
    RunError, extension, json_digest, likely_secret, plan_snapshot, root_name, save_plan,
    state_path,
};
use crate::{
    ProjectPaths,
    execution_files::{digest, read_bounded_text},
};

const MAX_DIFF_BYTES: u64 = 64 * 1024;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_FILES: u64 = 12;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod apply;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod target;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use apply::apply_patch;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub(crate) use apply::apply_verified_patch;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use apply::resume_patch;

#[derive(Serialize)]
pub struct PatchPreview {
    pub plan_id: String,
    pub goal: String,
    pub source_digest: String,
    pub requires_approval: bool,
    pub files: Vec<PatchFile>,
    pub diff: String,
}

pub fn plan_patch(
    paths: &ProjectPaths,
    config: &Config,
    goal: &str,
    patch: &Path,
    output: Option<&Path>,
) -> Result<TaskPlan, RunError> {
    let diff = read_bounded_text(paths, &config.security, patch, MAX_DIFF_BYTES)?.text;
    let files = inspect_diff(paths, config, &diff)?;
    let manifest = PatchManifest {
        diff,
        files,
        coding_verification: None,
    };
    let report = format!("report.{}", extension(config.reporting.output_format));
    let tasks = patch_tasks(&manifest.files, &report);
    let mut plan = plan_snapshot(paths, config, goal, report, tasks, json_digest(&manifest)?)?;
    plan.patch = Some(manifest);
    save_plan(paths, config, &plan, output)?;
    Ok(plan)
}

pub fn preview_patch(
    paths: &ProjectPaths,
    config: &Config,
    plan_id: Option<&str>,
) -> Result<PatchPreview, RunError> {
    let plan = load_patch_plan(paths, plan_id)?;
    let patch = verified_patch(&plan)?;
    let current = inspect_diff(paths, config, &patch.diff).map_err(|error| match error.code {
        "patch_mismatch" | "invalid_patch_target" | "invalid_input" => stale_patch(),
        _ => error,
    })?;
    if current != patch.files {
        return Err(stale_patch());
    }
    let patch = plan.patch.ok_or_else(invalid_plan)?;
    Ok(PatchPreview {
        plan_id: plan.id,
        goal: plan.goal,
        source_digest: plan.source_digest,
        requires_approval: true,
        files: patch.files,
        diff: patch.diff,
    })
}

pub fn prepare_patch(
    paths: &ProjectPaths,
    config: &Config,
    plan_id: Option<&str>,
    approval: Option<Approval>,
) -> Result<PatchPreview, RunError> {
    authorize_patch(config, approval)?;
    let preview = preview_patch(paths, config, plan_id)?;
    single_file(&preview.files)?;
    Ok(preview)
}

pub(super) fn authorize_patch(config: &Config, approval: Option<Approval>) -> Result<(), RunError> {
    if config.security.sandbox == Sandbox::ReadOnly
        || config.security.approval == Approval::Never
        || approval == Some(Approval::Never)
    {
        return Err(RunError::denied(
            "The current policy disallows patch application.",
        ));
    }
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err(unsupported_patch());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn apply_patch(
    _paths: &ProjectPaths,
    config: &Config,
    _approved: &PatchPreview,
    approval: Option<Approval>,
    _progress: impl Fn(&str),
) -> Result<super::RunOutcome, RunError> {
    authorize_patch(config, approval)?;
    Err(unsupported_patch())
}

fn unsupported_patch() -> RunError {
    RunError::new(
        8,
        "patch_unsupported",
        "Atomic patch application is available on macOS and Linux.",
    )
}

fn single_file(files: &[PatchFile]) -> Result<&PatchFile, RunError> {
    match files {
        [file] => Ok(file),
        _ => Err(RunError::invalid(
            "patch_requires_one_file",
            "Apply supports one file per patch plan. Preview supports multiple files.",
        )),
    }
}

fn load_patch_plan(paths: &ProjectPaths, plan_id: Option<&str>) -> Result<TaskPlan, RunError> {
    let state = state_path(paths)?;
    let missing = || {
        RunError::invalid(
            "patch_plan_not_found",
            "No matching patch plan in this project. Use 'iroute plan --patch' to save one.",
        )
    };
    if !state
        .try_exists()
        .map_err(|_| RunError::io("Could not inspect the project state."))?
    {
        return Err(missing());
    }
    let project_id = digest(root_name(paths)?.as_bytes());
    let plan = Store::load_patch_plan(&state, &project_id, plan_id)?.ok_or_else(missing)?;
    let valid = plan
        .id
        .strip_prefix("plan-")
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .is_some_and(|id| plan.id == format!("plan-{id}"));
    if !valid {
        return Err(invalid_plan());
    }
    Ok(plan)
}

fn verified_patch(plan: &TaskPlan) -> Result<&PatchManifest, RunError> {
    let patch = plan.patch.as_ref().ok_or_else(invalid_plan)?;
    if json_digest(&patch)? != plan.source_digest {
        return Err(invalid_plan());
    }
    Ok(patch)
}

fn invalid_plan() -> RunError {
    RunError::recovery(
        "invalid_patch_plan",
        "The saved patch manifest failed its integrity check.",
    )
}

fn stale_patch() -> RunError {
    RunError::new(
        4,
        "stale_source",
        "A patch target changed or is unavailable. Review the current files and create a new patch plan.",
    )
}

fn patch_tasks(files: &[PatchFile], report: &str) -> Vec<PlanTask> {
    vec![
        PlanTask {
            id: PATCH_TASK.into(),
            title: "Apply the reviewed patch".into(),
            kind: "code_edit".into(),
            dependencies: vec![],
            preferred_slot: None,
            complexity: 2,
            risk: "medium".into(),
            capabilities: vec![],
            inputs: files
                .iter()
                .map(|file| SourceRef {
                    path: file.path.clone(),
                    sha256: file.before_sha256.clone(),
                })
                .collect(),
            outputs: files.iter().map(|file| file.path.clone()).collect(),
            acceptance: vec!["Verify approved baselines and resulting file hashes".into()],
            requires_approval: true,
        },
        PlanTask {
            id: REPORT_TASK.into(),
            title: "Verify and record the patch outcome".into(),
            kind: "report".into(),
            dependencies: vec![PATCH_TASK.into()],
            preferred_slot: None,
            complexity: 1,
            risk: "low".into(),
            capabilities: vec![],
            inputs: vec![],
            outputs: vec![report.into()],
            acceptance: vec!["Record affected paths and verified file hashes".into()],
            requires_approval: false,
        },
    ]
}

type DiffLines<'a> = Peekable<SplitTerminator<'a, char>>;

fn inspect_diff(
    paths: &ProjectPaths,
    config: &Config,
    diff: &str,
) -> Result<Vec<PatchFile>, RunError> {
    Ok(resolve_diff(config, diff, |path| {
        let before = read_bounded_text(paths, &config.security, Path::new(path), MAX_FILE_BYTES)?;
        Ok((before.text, before.source.sha256))
    })?
    .into_iter()
    .map(|(file, _)| file)
    .collect())
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub(super) fn prepare_coding_diff(
    paths: &ProjectPaths,
    config: &Config,
    diff_path: &Path,
    artifact_policy: &iroute_core::Security,
    write_scope: &[String],
) -> Result<(PatchManifest, String), RunError> {
    let diff = read_coding_diff(paths, diff_path, artifact_policy)?;
    let mut resolved = resolve_coding_diff(paths, config, &diff, write_scope)?;
    if resolved.len() != 1 {
        return Err(RunError::invalid(
            "patch_requires_one_file",
            "This workflow requires a single-file patch.",
        ));
    }
    let (file, replacement) = resolved.pop().ok_or_else(invalid_diff)?;
    Ok((
        PatchManifest {
            diff,
            files: vec![file],
            coding_verification: None,
        },
        replacement,
    ))
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub(super) fn read_coding_diff(
    paths: &ProjectPaths,
    diff_path: &Path,
    artifact_policy: &iroute_core::Security,
) -> Result<String, RunError> {
    use crate::execution_files::snapshot_file;
    let (_, bytes) = snapshot_file(paths, artifact_policy, diff_path, MAX_DIFF_BYTES)?
        .ok_or_else(|| RunError::denied("The patch input must be a regular project file."))?;
    String::from_utf8(bytes).map_err(|_| invalid_diff())
}

#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub(super) fn resolve_coding_diff(
    paths: &ProjectPaths,
    config: &Config,
    diff: &str,
    write_scope: &[String],
) -> Result<Vec<(PatchFile, String)>, RunError> {
    use crate::execution_files::snapshot_file;
    resolve_diff(config, diff, |name| {
        if !write_scope.iter().any(|approved| approved == name) {
            return Err(RunError::new(
                4,
                "scope_expansion_required",
                "The diff targets a file outside the saved write scope. Save a new plan with explicit write scope.",
            ));
        }
        if Path::new(name).extension().and_then(|ext| ext.to_str()) != Some("rs") {
            return Err(RunError::invalid(
                "unsupported_coding_target",
                "Verified coding edits currently require a Rust source file.",
            ));
        }
        let (source, bytes) =
            snapshot_file(paths, &config.security, Path::new(name), MAX_FILE_BYTES)?
                .ok_or_else(stale_patch)?;
        let source_text = String::from_utf8(bytes).map_err(|_| invalid_diff())?;
        if likely_secret(&source_text) {
            return Err(RunError::denied(
                "The patch target contains common credential markers.",
            ));
        }
        Ok((source_text, source.sha256))
    })
}

fn resolve_diff(
    config: &Config,
    diff: &str,
    read: impl Fn(&str) -> Result<(String, String), RunError>,
) -> Result<Vec<(PatchFile, String)>, RunError> {
    if diff.len() as u64 > MAX_DIFF_BYTES {
        return Err(RunError::budget(
            "The patch exceeds the 64 KiB preview limit.",
        ));
    }
    if !diff.ends_with('\n')
        || diff.chars().any(|c| {
            (c.is_control() && !matches!(c, '\n' | '\t'))
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(invalid_diff());
    }
    if likely_secret(diff) {
        return Err(RunError::denied(
            "The patch contains common credential markers.",
        ));
    }

    let mut lines = diff.split_terminator('\n').peekable();
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();
    let limit = config.context.max_input_files.min(MAX_FILES);
    while lines.peek().is_some() {
        if files.len() as u64 >= limit {
            return Err(RunError::budget(
                "The patch exceeds the configured file count limit.",
            ));
        }
        let path = file_header(&mut lines)?;
        if path.len() > 240 || path.split('/').any(invalid_path_component) {
            return Err(RunError::denied(
                "Patch targets must use normalized project-relative paths.",
            ));
        }
        if !seen.insert(path) {
            return Err(RunError::invalid(
                "invalid_patch",
                "A file appears more than once in the patch.",
            ));
        }
        let (before, before_sha256) = read(path)?;
        if before.contains('\0') || (!before.is_empty() && !before.ends_with('\n')) {
            return Err(RunError::invalid(
                "invalid_patch_target",
                "Patch targets must be UTF-8 text with a final newline, or empty files.",
            ));
        }
        let after = apply_hunks(&mut lines, &before)?;
        if before == after {
            return Err(RunError::invalid(
                "invalid_patch",
                "Every target needs a text change.",
            ));
        }
        if after.len() as u64 > MAX_FILE_BYTES {
            return Err(RunError::budget(
                "The resulting file would exceed the 256 KiB preview limit.",
            ));
        }
        files.push((
            PatchFile {
                path: path.into(),
                before_sha256,
                after_sha256: digest(after.as_bytes()),
            },
            after,
        ));
    }
    if files.is_empty() {
        return Err(invalid_diff());
    }
    Ok(files)
}

fn invalid_path_component(component: &str) -> bool {
    matches!(component, "" | "." | "..")
        || (cfg!(windows) && (component.contains(':') || component.ends_with(['.', ' '])))
}

fn file_header<'a>(lines: &mut DiffLines<'a>) -> Result<&'a str, RunError> {
    let first = lines.next().ok_or_else(invalid_diff)?;
    let git_header = first.strip_prefix("diff --git ");
    let before = if git_header.is_some() {
        if let Some(index) = lines.peek().and_then(|line| line.strip_prefix("index ")) {
            let mut fields = index.split(' ');
            let valid_hashes = fields
                .next()
                .and_then(|pair| pair.split_once(".."))
                .is_some_and(|(old, new)| is_abbreviated_hash(old) && is_abbreviated_hash(new));
            if !valid_hashes
                || !matches!(fields.next(), None | Some("100644" | "100755"))
                || fields.next().is_some()
            {
                return Err(invalid_diff());
            }
            lines.next();
        }
        lines.next().ok_or_else(invalid_diff)?
    } else {
        first
    };
    let path = header_path(before, "--- a/")?;
    let after = header_path(lines.next().ok_or_else(invalid_diff)?, "+++ b/")?;
    if after != path || git_header.is_some_and(|header| header != format!("a/{path} b/{path}")) {
        return Err(invalid_diff());
    }
    Ok(path)
}

fn header_path<'a>(line: &'a str, prefix: &str) -> Result<&'a str, RunError> {
    let name = line.strip_prefix(prefix).ok_or_else(invalid_diff)?;
    let path = name.strip_suffix('\t').unwrap_or(name);
    if path.is_empty() || path.contains(['\t', '\\', '"']) {
        return Err(invalid_diff());
    }
    Ok(path)
}

fn is_abbreviated_hash(value: &str) -> bool {
    (4..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn apply_hunks(lines: &mut DiffLines<'_>, baseline: &str) -> Result<String, RunError> {
    let source: Vec<_> = baseline.split_terminator('\n').collect();
    let mut output = String::with_capacity(baseline.len());
    let mut cursor = 0;
    let mut written = 0;
    let mut hunks = 0;
    while let Some(header) = lines.peek().filter(|line| line.starts_with("@@ ")) {
        let ranges = header[3..].split_once(" @@").ok_or_else(invalid_diff)?.0;
        let (old, new) = ranges.split_once(' ').ok_or_else(invalid_diff)?;
        let (start, mut old_left) = parse_range(old, '-')?;
        let (new_start, mut new_left) = parse_range(new, '+')?;
        lines.next();
        let unchanged = source.get(cursor..start).ok_or_else(mismatch)?;
        for text in unchanged {
            push_line(&mut output, text);
        }
        written += unchanged.len();
        cursor = start;
        if written != new_start {
            return Err(invalid_diff());
        }

        while old_left != 0 || new_left != 0 {
            let line = lines.next().ok_or_else(invalid_diff)?;
            let (before, after) = match line.as_bytes().first() {
                Some(b' ') => (true, true),
                Some(b'-') => (true, false),
                Some(b'+') => (false, true),
                _ => return Err(invalid_diff()),
            };
            let text = &line[1..];
            if before {
                old_left = old_left.checked_sub(1).ok_or_else(invalid_diff)?;
                if source.get(cursor).copied() != Some(text) {
                    return Err(mismatch());
                }
                cursor += 1;
            }
            if after {
                new_left = new_left.checked_sub(1).ok_or_else(invalid_diff)?;
                push_line(&mut output, text);
                written += 1;
            }
        }
        hunks += 1;
    }
    if hunks == 0 {
        return Err(invalid_diff());
    }
    for text in &source[cursor..] {
        push_line(&mut output, text);
    }
    Ok(output)
}

fn parse_range(value: &str, sign: char) -> Result<(usize, usize), RunError> {
    let value = value.strip_prefix(sign).ok_or_else(invalid_diff)?;
    let (start, count) = value.split_once(',').unwrap_or((value, "1"));
    let parse = |number: &str| number.parse::<usize>().map_err(|_| invalid_diff());
    let start = parse(start)?;
    let count = parse(count)?;
    let offset = if count == 0 {
        start
    } else {
        start.checked_sub(1).ok_or_else(invalid_diff)?
    };
    Ok((offset, count))
}

fn push_line(output: &mut String, text: &str) {
    output.push_str(text);
    output.push('\n');
}

fn invalid_diff() -> RunError {
    RunError::invalid(
        "invalid_patch",
        "Use a Git-style unified text diff that edits existing files in place.",
    )
}

fn mismatch() -> RunError {
    RunError::new(
        4,
        "patch_mismatch",
        "The patch does not match the workspace at its stated line numbers.",
    )
}
