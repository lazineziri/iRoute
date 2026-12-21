use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use iroute_core::{
    Config,
    report::{Evidence, RepositoryScope, ReviewFocus, SourceRef, VerifiedDraft},
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    ProjectPaths,
    execution::{RunError, json_digest, likely_secret},
    execution_files::{
        Input, digest, inspect_output_path, read_bounded_input, read_input, relative_path,
    },
};

const MAX_INDEX_BYTES: u64 = 2 * 1024 * 1024;
const MAX_REVIEW_FILE_BYTES: u64 = 256 * 1024;
const FILE_EXCERPT_BYTES: usize = 2048;
const FILE_EXCERPT_LINES: usize = 48;
const MAX_CONTEXT_BYTES: usize = 12 * 1024;
const MAX_REVIEW_FILES: usize = 12;
const MAX_SCANNED_FILES: usize = 128;
const MAX_BATCH_SCAN: usize = 2048;
const MAX_BATCHES: usize = 64;
const MAX_RANGES_PER_BATCH: usize = 19;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct Sources {
    pub files: Vec<Input>,
    pub repository: Option<RepositoryScope>,
}

pub(crate) struct BatchedSources {
    pub scope: RepositoryScope,
    pub files: Vec<SourceRef>,
    pub batches: Vec<Sources>,
}

impl BatchedSources {
    pub fn range_count(&self) -> usize {
        self.batches.iter().map(|batch| batch.files.len()).sum()
    }

    pub fn fingerprint(&self) -> Result<String, RunError> {
        let boundaries: Vec<_> = self
            .batches
            .iter()
            .map(|batch| {
                batch
                    .files
                    .iter()
                    .map(|input| (&input.source, input.first_line, input.text.lines().count()))
                    .collect::<Vec<_>>()
            })
            .collect();
        json_digest(&("batched-review-v1", &self.scope, boundaries))
    }
}

#[derive(Serialize)]
pub(crate) struct Citation<'a> {
    pub path: String,
    pub line: usize,
    pub quote: &'a str,
    pub sha256: &'a str,
}

impl Sources {
    pub fn references(&self) -> Vec<SourceRef> {
        self.files
            .iter()
            .map(|input| input.source.clone())
            .collect()
    }

    pub fn fingerprint(&self) -> Result<String, RunError> {
        if let Some(repository) = &self.repository {
            json_digest(&(repository, self.references()))
        } else {
            Ok(self
                .files
                .first()
                .map_or_else(|| digest(b""), |input| input.source.sha256.clone()))
        }
    }

    pub fn verify(&self, candidate: &str) -> Result<VerifiedDraft, RunError> {
        let text = self.verifier_text();
        let draft =
            VerifiedDraft::check(candidate, text.as_deref()).map_err(RunError::incomplete)?;
        if self.repository.is_some() && draft.points().len() != draft.evidence().len() {
            return Err(RunError::incomplete(
                "Every repository finding needs its own verified citation.",
            ));
        }
        Ok(draft)
    }

    pub fn verify_candidate(&self, candidate: &str) -> Result<VerifiedDraft, RunError> {
        let text = self.verifier_text();
        if let (Some(_), Some(text)) = (&self.repository, text.as_deref()) {
            VerifiedDraft::check_repository(candidate, text)
        } else {
            VerifiedDraft::check(candidate, text.as_deref())
        }
        .map_err(RunError::incomplete)
    }

    fn verifier_text(&self) -> Option<Cow<'_, str>> {
        if self.repository.is_some() {
            Some(Cow::Owned(
                self.files
                    .iter()
                    .flat_map(|input| input.text.lines())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ))
        } else {
            self.files
                .first()
                .map(|input| Cow::Borrowed(input.text.as_str()))
        }
    }

    pub fn model_lines(&self) -> Value {
        let lines: Vec<_> = self
            .files
            .iter()
            .flat_map(|input| input.text.lines())
            .enumerate()
            .map(|(index, line)| (index + 1, line))
            .collect();
        json!(lines)
    }

    pub fn model_files(&self, redact: bool) -> (Value, Vec<usize>) {
        let mut evidence_line = 0;
        let mut citable_lines = Vec::new();
        let files: Vec<_> = self
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let lines: Vec<_> = file
                    .text
                    .lines()
                    .map(|text| {
                        evidence_line += 1;
                        if !text.trim().is_empty() {
                            citable_lines.push(evidence_line);
                        }
                        json!({"evidence_line": evidence_line, "text": text})
                    })
                    .collect();
                let mut range =
                    json!({"path": display_path(index, &file.source, redact), "lines": lines});
                if file.first_line != 1 {
                    range["first_line"] = json!(file.first_line);
                }
                range
            })
            .collect();
        (json!(files), citable_lines)
    }

    pub fn citations<'a>(
        &'a self,
        evidence: &'a [Evidence],
        redact: bool,
    ) -> Result<Vec<Citation<'a>>, RunError> {
        evidence
            .iter()
            .map(|item| {
                let mut line = item.line;
                for (index, file) in self.files.iter().enumerate() {
                    let lines = file.text.lines().count();
                    if line > 0 && line <= lines {
                        return Ok(Citation {
                            path: display_path(index, &file.source, redact),
                            line: file.first_line + line - 1,
                            quote: &item.quote,
                            sha256: &file.source.sha256,
                        });
                    }
                    line = line.saturating_sub(lines);
                }
                Err(RunError::incomplete(
                    "A verified quotation has no matching source path.",
                ))
            })
            .collect()
    }

    pub fn recheck_files(&self, paths: &ProjectPaths, config: &Config) -> Result<(), RunError> {
        let scope = self.repository.as_ref().ok_or_else(stale_source)?;
        let tracked = tracked_paths(paths, &scope.path).map_err(recovery_source_error)?;
        let mut checked = BTreeSet::new();
        for input in &self.files {
            if checked.insert(&input.source.path) {
                if !tracked.contains(&input.source.path) {
                    return Err(stale_source());
                }
                let current = review_source(paths, config, &input.source.path)
                    .map_err(recovery_source_error)?;
                if current.source != input.source {
                    return Err(stale_source());
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn display_path(index: usize, source: &SourceRef, redact: bool) -> String {
    if redact {
        format!("source-{}", index + 1)
    } else {
        source.path.clone()
    }
}

pub(crate) fn collect(
    paths: &ProjectPaths,
    config: &Config,
    requested: Option<&Path>,
    focus: ReviewFocus,
) -> Result<Sources, RunError> {
    let (scope, candidates) = review_scope(paths, config, requested)?;
    let ordered = ordered_paths(&candidates, focus);
    let limit = (config.context.max_input_files.min(MAX_REVIEW_FILES as u64)) as usize;
    let mut files = Vec::new();
    let mut total_bytes: usize = 0;
    let mut excerpted_files = 0;

    for path in ordered.into_iter().take(MAX_SCANNED_FILES) {
        if files.len() == limit {
            break;
        }
        let Ok((input, excerpted)) = review_file(paths, config, path) else {
            continue;
        };
        if total_bytes.saturating_add(input.text.len()) > MAX_CONTEXT_BYTES {
            continue;
        }
        total_bytes += input.text.len();
        excerpted_files += usize::from(excerpted);
        files.push(input);
    }

    if files.is_empty() {
        return Err(no_sources());
    }
    Ok(Sources {
        repository: Some(RepositoryScope {
            path: scope,
            focus,
            tracked_files: candidates.len(),
            selected_files: files.len(),
            excerpted_files,
        }),
        files,
    })
}

pub(crate) fn collect_batched(
    paths: &ProjectPaths,
    config: &Config,
    requested: Option<&Path>,
    focus: ReviewFocus,
) -> Result<BatchedSources, RunError> {
    let (scope, candidates) = review_scope(paths, config, requested)?;
    let ordered = ordered_paths(&candidates, focus);
    let too_large = || {
        RunError::budget(
            "The review scope exceeds the file or batch limit. Select a narrower path or raise the configured input file limit.",
        )
    };
    if ordered.len() > MAX_BATCH_SCAN {
        return Err(too_large());
    }
    let mut files = Vec::new();
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut batch_bytes = 0;
    let mut excerpted_files = 0;
    for path in ordered {
        let Ok(input) = review_source(paths, config, path) else {
            continue;
        };
        if files.len() as u64 >= config.context.max_input_files {
            return Err(too_large());
        }
        let (ranges, clipped) = source_ranges(&input);
        if ranges.is_empty() {
            continue;
        }
        excerpted_files += usize::from(clipped);
        files.push(input.source);
        for range in ranges {
            if batch.len() == MAX_RANGES_PER_BATCH
                || batch_bytes + range.text.len() > MAX_CONTEXT_BYTES
            {
                batches.push(std::mem::take(&mut batch));
                if batches.len() == MAX_BATCHES {
                    return Err(too_large());
                }
                batch_bytes = 0;
            }
            batch_bytes += range.text.len();
            batch.push(range);
        }
    }
    if batch.is_empty() {
        return Err(no_sources());
    }
    batches.push(batch);
    let scope = RepositoryScope {
        path: scope,
        focus,
        tracked_files: candidates.len(),
        selected_files: files.len(),
        excerpted_files,
    };
    Ok(BatchedSources {
        batches: batches
            .into_iter()
            .map(|files| Sources {
                files,
                repository: Some(scope.clone()),
            })
            .collect(),
        scope,
        files,
    })
}

fn source_ranges(input: &Input) -> (Vec<Input>, bool) {
    let mut ranges = Vec::new();
    let mut text = String::new();
    let mut first = 1;
    let mut clipped = false;
    for (index, line) in input.text.lines().enumerate() {
        let number = index + 1;
        let mut end = line.len().min(FILE_EXCERPT_BYTES - 1);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        clipped |= end < line.len();
        if number - first == FILE_EXCERPT_LINES || text.len() + end + 1 > FILE_EXCERPT_BYTES {
            push_range(&mut ranges, input, first, &mut text);
            first = number;
        }
        text.push_str(&line[..end]);
        text.push('\n');
    }
    push_range(&mut ranges, input, first, &mut text);
    (ranges, clipped)
}

fn push_range(ranges: &mut Vec<Input>, input: &Input, first_line: usize, text: &mut String) {
    if text.trim().is_empty() {
        text.clear();
    } else {
        ranges.push(Input {
            source: input.source.clone(),
            text: std::mem::take(text),
            first_line,
        });
    }
}

fn no_sources() -> RunError {
    RunError::invalid(
        "no_review_sources",
        "This scope contains no eligible Git-tracked text files.",
    )
}

fn review_scope(
    paths: &ProjectPaths,
    config: &Config,
    requested: Option<&Path>,
) -> Result<(String, BTreeSet<String>), RunError> {
    let target = requested.unwrap_or(Path::new("."));
    let relative = relative_path(&paths.root, target)
        .ok_or_else(|| RunError::denied("A review path must stay inside the project."))?;
    if !relative.as_os_str().is_empty() {
        let checked = inspect_output_path(paths, &config.security, &relative)?;
        let metadata = fs::symlink_metadata(checked).map_err(|_| {
            RunError::invalid("invalid_review_path", "The review path does not exist.")
        })?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(RunError::denied(
                "A review path must be a regular file or directory.",
            ));
        }
    }
    let scope = if relative.as_os_str().is_empty() {
        "."
    } else {
        relative.to_str().ok_or_else(|| {
            RunError::invalid("invalid_review_path", "The review path must be UTF-8.")
        })?
    };
    Ok((scope.to_owned(), tracked_paths(paths, scope)?))
}

fn ordered_paths(candidates: &BTreeSet<String>, focus: ReviewFocus) -> Vec<&str> {
    let mut ordered: Vec<_> = candidates
        .iter()
        .map(String::as_str)
        .filter(|path| source_name(path))
        .collect();
    ordered.sort_by_key(|path| (priority(path, focus), *path));
    ordered
}

pub(crate) fn restore(
    paths: &ProjectPaths,
    config: &Config,
    refs: &[SourceRef],
    manifest: Option<&RepositoryScope>,
) -> Result<Sources, RunError> {
    let Some(manifest) = manifest else {
        return match refs {
            [] => Ok(Sources::default()),
            [source] => {
                let current = read_input(paths, &config.security, Path::new(&source.path))
                    .map_err(recovery_source_error)?;
                if current.source != *source {
                    return Err(stale_source());
                }
                Ok(Sources {
                    files: vec![current],
                    repository: None,
                })
            }
            _ => Err(RunError::incomplete(
                "The input manifest has an unexpected shape.",
            )),
        };
    };
    if refs.is_empty()
        || refs.len() != manifest.selected_files
        || refs.len() > MAX_REVIEW_FILES
        || refs.len() as u64 > config.context.max_input_files
        || relative_path(&paths.root, Path::new(&manifest.path)).is_none()
    {
        return Err(RunError::denied(
            "The saved review context exceeds the current input policy.",
        ));
    }
    let tracked = tracked_paths(paths, &manifest.path).map_err(recovery_source_error)?;
    let mut files = Vec::new();
    let mut bytes = 0;
    let mut excerpted_count = 0;
    for source in refs {
        if !tracked.contains(&source.path) || !source_name(&source.path) {
            return Err(stale_source());
        }
        let (file, excerpted) =
            review_file(paths, config, &source.path).map_err(recovery_source_error)?;
        if file.source != *source {
            return Err(stale_source());
        }
        bytes += file.text.len();
        excerpted_count += usize::from(excerpted);
        files.push(file);
    }
    if bytes > MAX_CONTEXT_BYTES || excerpted_count != manifest.excerpted_files {
        return Err(stale_source());
    }
    Ok(Sources {
        files,
        repository: Some(manifest.clone()),
    })
}

fn recovery_source_error(error: RunError) -> RunError {
    if error.exit == 4 {
        error
    } else {
        stale_source()
    }
}

pub(crate) fn stale_source() -> RunError {
    RunError::new(
        4,
        "stale_source",
        "A source changed or is unavailable. Start a new run to use the current input.",
    )
}

fn review_file(
    paths: &ProjectPaths,
    config: &Config,
    name: &str,
) -> Result<(Input, bool), RunError> {
    let mut input = review_source(paths, config, name)?;
    let original_size = input.text.len();
    if original_size > FILE_EXCERPT_BYTES {
        let mut end = FILE_EXCERPT_BYTES;
        while !input.text.is_char_boundary(end) {
            end -= 1;
        }
        let complete_line = input.text[..end].rfind('\n').map_or(end, |index| index + 1);
        input.text.truncate(complete_line);
    }
    if let Some((offset, _)) = input.text.match_indices('\n').nth(FILE_EXCERPT_LINES - 1) {
        input.text.truncate(offset + 1);
    }
    if input.text.trim().is_empty() {
        return Err(RunError::invalid(
            "invalid_input",
            "The bounded source excerpt is empty.",
        ));
    }
    let excerpted = input.text.len() < original_size;
    Ok((input, excerpted))
}

fn review_source(paths: &ProjectPaths, config: &Config, name: &str) -> Result<Input, RunError> {
    let input = read_bounded_input(
        paths,
        &config.security,
        Path::new(name),
        MAX_REVIEW_FILE_BYTES,
    )?;
    if likely_secret(&input.text)
        || input
            .text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
    {
        return Err(RunError::denied(
            "A review source contains protected content.",
        ));
    }
    Ok(input)
}

pub(crate) fn safe_source_name(path: &str) -> bool {
    path.len() <= 240
        && !path.chars().any(|character| {
            character.is_control()
                || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn source_name(path: &str) -> bool {
    if !safe_source_name(path) {
        return false;
    }
    let name = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name.starts_with('.')
        || matches!(
            name,
            "Cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
        )
    {
        return false;
    }
    let extension = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    matches!(
        extension,
        "rs" | "py"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "go"
            | "java"
            | "cs"
            | "swift"
            | "kt"
            | "rb"
            | "php"
            | "sql"
            | "sh"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "md"
            | "txt"
    ) || matches!(name, "Makefile" | "Dockerfile")
}

fn priority(path: &str, focus: ReviewFocus) -> u8 {
    let path = path.to_ascii_lowercase();
    let preferred = match focus {
        ReviewFocus::Security => [
            "auth",
            "security",
            "policy",
            "permission",
            "token",
            "config",
        ]
        .as_slice(),
        ReviewFocus::Quality => ["src/", "test", "lib", "main"].as_slice(),
        ReviewFocus::Architecture => [
            "architecture",
            "readme",
            "main",
            "lib",
            "cargo.toml",
            "package.json",
        ]
        .as_slice(),
    };
    u8::from(!preferred.iter().any(|keyword| path.contains(keyword)))
}

pub(crate) fn tracked_paths(
    paths: &ProjectPaths,
    scope: &str,
) -> Result<BTreeSet<String>, RunError> {
    let (success, bytes) = read_git(paths, None, &["ls-files", "--cached", "-z", "--", scope])?;
    if !success {
        return Err(RunError::invalid(
            "not_git_repository",
            "Repository review requires a readable Git index.",
        ));
    }
    Ok(bytes
        .split(|byte| *byte == 0)
        .filter_map(|bytes| {
            let value = std::str::from_utf8(bytes).ok()?;
            let path = relative_path(&paths.root, Path::new(value))?;
            if path.as_os_str().is_empty() {
                return None;
            }
            path.to_str().map(str::to_owned)
        })
        .collect())
}

pub(crate) fn read_git(
    paths: &ProjectPaths,
    work_tree: Option<&Path>,
    args: &[&str],
) -> Result<(bool, Vec<u8>), RunError> {
    git_at(&paths.root, work_tree, args)
}

pub(crate) fn git_at(
    directory: &Path,
    work_tree: Option<&Path>,
    args: &[&str],
) -> Result<(bool, Vec<u8>), RunError> {
    let git = trusted_git().ok_or_else(|| {
        RunError::new(
            8,
            "git_unavailable",
            "A system Git installation is required for repository inspection.",
        )
    })?;
    let mut command = Command::new(git);
    command
        .current_dir(directory)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "--literal-pathspecs",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(work_tree) = work_tree {
        command.env("GIT_WORK_TREE", work_tree);
    }
    let mut child = command
        .spawn()
        .map_err(|_| RunError::io("Could not start the Git index reader."))?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| RunError::io("Could not read the Git index."))?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        output
            .take(MAX_INDEX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() < GIT_TIMEOUT => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(RunError::io(
                    "The Git index reader did not finish within its deadline.",
                ));
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| RunError::io("The Git index reader stopped."))?
        .map_err(|_: io::Error| RunError::io("Could not read Git index paths."))?;
    if bytes.len() as u64 > MAX_INDEX_BYTES {
        return Err(RunError::budget(
            "The Git scope is too large. Select a narrower project path.",
        ));
    }
    Ok((status?.success(), bytes))
}

fn trusted_git() -> Option<PathBuf> {
    let candidates = if cfg!(windows) {
        [
            r"C:\Program Files\Git\cmd\git.exe",
            r"C:\Program Files (x86)\Git\cmd\git.exe",
        ]
    } else {
        ["/usr/bin/git", "/bin/git"]
    };
    candidates
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}
