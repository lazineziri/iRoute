use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use iroute_core::Config;
use serde::{Deserialize, Serialize};

use crate::{
    ProjectPaths,
    execution::RunError,
    execution_files::snapshot_file,
    impact::{Analysis, Relation},
};

const MAX_CONTEXT_BYTES: u64 = 64 * 1024;
const MAX_CONTEXT_FILES: u64 = 64;
const MAX_CONTEXT_RANGES: usize = 96;
const MAX_LINES_PER_RANGE: usize = 40;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRole {
    Target,
    WriteScope,
    Contract,
    Test,
    Consumer,
    Dependency,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ContextRange {
    pub path: String,
    pub sha256: String,
    pub start_line: usize,
    pub end_line: usize,
    pub role: ContextRole,
    pub bytes: usize,
}

#[derive(Deserialize, Serialize)]
pub struct ContextManifest {
    pub schema_version: u8,
    pub index_revision: String,
    pub read_roots: Vec<String>,
    pub max_context_tokens: u64,
    pub max_context_files: u64,
    pub source_bytes: usize,
    pub ranges: Vec<ContextRange>,
    pub omitted_ranges: usize,
    pub truncated: bool,
}

#[derive(Serialize)]
pub struct Excerpt {
    #[serde(flatten)]
    pub range: ContextRange,
    pub text: String,
}

pub(super) struct CompiledContext {
    pub manifest: ContextManifest,
    pub excerpts: Vec<Excerpt>,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Candidate<'a> {
    role: ContextRole,
    path: &'a str,
    first: usize,
    last: usize,
}

impl Candidate<'_> {
    fn required(self) -> bool {
        matches!(self.role, ContextRole::Target | ContextRole::WriteScope)
    }
}

pub(super) fn compile(
    paths: &ProjectPaths,
    config: &Config,
    analysis: &Analysis,
    write_paths: &[String],
    requested_tokens: Option<u64>,
) -> Result<CompiledContext, RunError> {
    let max_tokens = requested_tokens
        .unwrap_or(MAX_CONTEXT_BYTES)
        .min(config.context.max_context_tokens)
        .min(MAX_CONTEXT_BYTES);
    if max_tokens == 0 {
        return Err(RunError::invalid(
            "invalid_context_budget",
            "Choose a positive context limit.",
        ));
    }
    let max_files = config.context.max_input_files.min(MAX_CONTEXT_FILES);
    let mut manifest = ContextManifest {
        schema_version: 1,
        index_revision: analysis.index.fingerprint.clone(),
        read_roots: config.security.allowed_paths.clone(),
        max_context_tokens: max_tokens,
        max_context_files: max_files,
        source_bytes: 0,
        ranges: Vec::new(),
        omitted_ranges: 0,
        truncated: analysis.report.truncated,
    };
    let mut excerpts = Vec::new();
    let mut sources = BTreeMap::new();
    for candidate in candidates(analysis, write_paths) {
        if manifest.ranges.iter().any(|range: &ContextRange| {
            range.path == candidate.path
                && range.start_line <= candidate.first
                && range.end_line >= candidate.last
        }) {
            continue;
        }
        let remaining = max_tokens as usize - manifest.source_bytes;
        if remaining == 0
            || manifest.ranges.len() >= MAX_CONTEXT_RANGES
            || (!sources.contains_key(candidate.path) && sources.len() as u64 >= max_files)
        {
            omit(&mut manifest, candidate)?;
            continue;
        }
        let metadata = analysis.index.files.get(candidate.path).ok_or_else(stale)?;
        if !sources.contains_key(candidate.path) {
            let Some((reference, bytes)) = snapshot_file(
                paths,
                &config.security,
                Path::new(candidate.path),
                metadata.bytes as u64,
            )
            .map_err(|_| stale())?
            else {
                return Err(stale());
            };
            if reference.sha256 != metadata.sha256 {
                return Err(stale());
            }
            let text = String::from_utf8(bytes).map_err(|_| stale())?;
            sources.insert(candidate.path, text);
        }
        let text = &sources[candidate.path];
        let Some((excerpt, last, truncated)) =
            excerpt(text, candidate.first, candidate.last, remaining)
        else {
            omit(&mut manifest, candidate)?;
            continue;
        };
        let range = ContextRange {
            path: candidate.path.to_owned(),
            sha256: metadata.sha256.clone(),
            start_line: candidate.first,
            end_line: last,
            role: candidate.role,
            bytes: excerpt.len(),
        };
        manifest.truncated |= truncated;
        manifest.source_bytes += excerpt.len();
        manifest.ranges.push(range.clone());
        excerpts.push(Excerpt {
            range,
            text: excerpt,
        });
    }
    Ok(CompiledContext { manifest, excerpts })
}

fn candidates<'a>(analysis: &'a Analysis, write_paths: &'a [String]) -> BTreeSet<Candidate<'a>> {
    let report = &analysis.report;
    let target = report.target.path.as_str();
    let (first, last) = analysis.target_lines;
    let mut result = BTreeSet::from([Candidate {
        role: ContextRole::Target,
        path: target,
        first,
        last,
    }]);
    result.extend(
        write_paths
            .iter()
            .filter(|path| path.as_str() != target)
            .map(|path| Candidate {
                role: ContextRole::WriteScope,
                path,
                first: 1,
                last: MAX_LINES_PER_RANGE,
            }),
    );
    for edge in &report.incoming {
        let (first, last) = edge.evidence.lines();
        let role = match edge.relation {
            Relation::Tests => ContextRole::Test,
            Relation::Implements | Relation::Extends => ContextRole::Contract,
            _ => ContextRole::Consumer,
        };
        result.insert(Candidate {
            role,
            path: &edge.evidence.path,
            first,
            last,
        });
    }
    for edge in &report.outgoing {
        let first = edge.to.line.unwrap_or(1);
        let role = if edge.to.kind == "interface"
            || matches!(edge.relation, Relation::Implements | Relation::Extends)
        {
            ContextRole::Contract
        } else {
            ContextRole::Dependency
        };
        result.insert(Candidate {
            role,
            path: &edge.to.path,
            first,
            last: first + 5,
        });
    }
    result
}

pub(super) fn excerpt(
    text: &str,
    first: usize,
    last: usize,
    remaining: usize,
) -> Option<(String, usize, bool)> {
    if text.is_empty() && first == 1 {
        return Some((String::new(), 1, false));
    }
    let count = last.saturating_sub(first) + 1;
    let mut lines = text.split_inclusive('\n').skip(first.saturating_sub(1));
    let mut result = String::new();
    let mut admitted = 0;
    let mut truncated = false;
    for line in lines.by_ref().take(count.min(MAX_LINES_PER_RANGE)) {
        if result.len() + line.len() > remaining {
            truncated = true;
            break;
        }
        result.push_str(line);
        admitted += 1;
    }
    if admitted == MAX_LINES_PER_RANGE && count > admitted && lines.next().is_some() {
        truncated = true;
    }
    if admitted == 0 && !truncated && text.ends_with('\n') && first == text.lines().count() + 1 {
        return Some((String::new(), first, false));
    }
    (admitted > 0).then(|| (result, first + admitted - 1, truncated))
}

fn omit(manifest: &mut ContextManifest, candidate: Candidate<'_>) -> Result<(), RunError> {
    if candidate.required() {
        return Err(RunError::budget(
            "The context budget cannot fit the target and explicit write scope.",
        ));
    }
    manifest.omitted_ranges += 1;
    manifest.truncated = true;
    Ok(())
}

fn stale() -> RunError {
    RunError::recovery(
        "stale_source",
        "A selected source changed during context compilation. Retry the command.",
    )
}

#[cfg(test)]
mod tests {
    use super::excerpt;

    #[test]
    fn never_splits_a_utf8_source_line_to_fit_the_budget() {
        assert!(excerpt("🦀\n", 1, 1, 4).is_none());
        assert_eq!(
            excerpt("🦀\nnext\n", 1, 2, 5),
            Some(("🦀\n".into(), 1, true))
        );
    }
}
