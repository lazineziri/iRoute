mod graph;
mod lsp;
mod syntax;

use std::{
    path::Path,
    time::{Duration, Instant},
};

use iroute_core::Config;
use iroute_storage::{IndexFileKind, RepositoryIndex};
use serde::Serialize;

use crate::{ProjectPaths, execution::RunError, repository_index::scan_sources};
use graph::Graph;
pub use syntax::Relation;
use syntax::{Language, Parsed, SourceRange};

const MAX_RESULT_EDGES: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Incoming,
    Outgoing,
    Both,
}

#[derive(Serialize)]
pub struct Evidence {
    pub path: String,
    pub sha256: String,
    #[serde(flatten)]
    range: SourceRange,
}

impl Evidence {
    pub fn line(&self) -> usize {
        self.range.start_line
    }

    pub(crate) fn lines(&self) -> (usize, usize) {
        (self.range.start_line, self.range.end_line)
    }
}

#[derive(Serialize)]
pub struct ImpactNode {
    pub name: String,
    pub kind: &'static str,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
}

#[derive(Serialize)]
pub struct ImpactEdge {
    pub from: ImpactNode,
    pub to: ImpactNode,
    pub relation: Relation,
    pub provenance: &'static str,
    pub confidence: &'static str,
    pub evidence: Evidence,
}

#[derive(Serialize)]
pub struct UnknownDependency {
    pub reason: &'static str,
    pub relation: Relation,
    pub confidence: &'static str,
    pub evidence: Evidence,
}

#[derive(Serialize)]
pub struct ImpactReport {
    pub project: String,
    pub index_revision: String,
    pub target: ImpactNode,
    pub direction: Direction,
    pub depth: u8,
    pub incoming: Vec<ImpactEdge>,
    pub outgoing: Vec<ImpactEdge>,
    pub unknown: Vec<UnknownDependency>,
    pub coverage: Vec<&'static str>,
    pub truncated: bool,
}

struct File {
    path: String,
    sha256: String,
    language: Language,
    test: bool,
    parsed: Parsed,
}

pub fn analyze(
    paths: &ProjectPaths,
    config: &Config,
    target: &str,
    direction: Direction,
    depth: u8,
    language_server: Option<&Path>,
) -> Result<ImpactReport, RunError> {
    Ok(collect(paths, config, target, direction, depth, language_server)?.report)
}

pub(crate) struct Analysis {
    pub report: ImpactReport,
    pub index: RepositoryIndex,
    pub target_lines: (usize, usize),
}

pub(crate) fn collect(
    paths: &ProjectPaths,
    config: &Config,
    target: &str,
    direction: Direction,
    depth: u8,
    language_server: Option<&Path>,
) -> Result<Analysis, RunError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut syntax_budget = 750_000;
    let mut files = Vec::new();
    let mut manifests = Vec::new();
    let semantic = language_server
        .map(|server| lsp::Snapshot::new(server, config))
        .transpose()?;
    let index = scan_sources(paths, config, |path, index_entry, text| {
        if let Some(semantic) = &semantic {
            semantic.copy(path, text)?;
        }
        let language = match index_entry.kind {
            IndexFileKind::RustSource => Language::Rust,
            IndexFileKind::TypeScriptSource if path.ends_with(".tsx") => Language::Tsx,
            IndexFileKind::TypeScriptSource => Language::TypeScript,
            IndexFileKind::CargoManifest => {
                manifests.push(path.to_owned());
                return Ok(());
            }
            _ => return Ok(()),
        };
        let test = path
            .split('/')
            .any(|part| matches!(part, "tests" | "__tests__"))
            || [".test.ts", ".test.tsx", ".spec.ts", ".spec.tsx"]
                .iter()
                .any(|suffix| path.ends_with(suffix));
        files.push(File {
            path: path.to_owned(),
            sha256: index_entry.sha256.clone(),
            language,
            test,
            parsed: syntax::parse(language, text, deadline, &mut syntax_budget)?,
        });
        Ok(())
    })?;
    let mut graph = Graph::build(&files, &manifests, deadline)?;
    let requested_line = target
        .rsplit_once(':')
        .and_then(|(_, line)| line.parse::<usize>().ok());
    let target = graph.select(&paths.root, target)?;
    let mut target_lines = graph.source_lines(target);
    if let Some(line) = requested_line {
        target_lines.0 = line;
        if target.symbol.is_none() {
            target_lines.1 = line;
        }
    }
    let semantic_status = semantic
        .as_ref()
        .map(|snapshot| snapshot.enrich(&mut graph, target));
    let mut report = graph.trace(target, direction, depth);
    if let Some(status) = semantic_status {
        report.coverage.push(status);
    }
    report.project = paths.root.to_string_lossy().into_owned();
    report.index_revision.clone_from(&index.fingerprint);
    Ok(Analysis {
        report,
        index,
        target_lines,
    })
}

fn module_path(base: &Path, import: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut path = base.to_path_buf();
    for part in Path::new(import).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if path.pop() => {}
            Component::Normal(part) => path.push(part),
            _ => return None,
        }
    }
    Some(path)
}
