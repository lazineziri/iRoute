use std::{fmt::Write, path::Path};

use iroute_app::ProjectPaths;
use iroute_app::impact::{self, Direction};
use iroute_app::repository_index::{self, IndexStatus};
use iroute_core::Config;

use crate::{
    Failure, Response,
    grammar::{ImpactDirection, RepoCommand},
};

pub fn impact(
    paths: &ProjectPaths,
    config: &Config,
    target: &str,
    direction: ImpactDirection,
    depth: u8,
    language_server: Option<&Path>,
) -> Result<Response, Failure> {
    let direction = match direction {
        ImpactDirection::Incoming => Direction::Incoming,
        ImpactDirection::Outgoing => Direction::Outgoing,
        ImpactDirection::Both => Direction::Both,
    };
    let report = impact::analyze(paths, config, target, direction, depth, language_server)?;
    let mut text = format!("Impact of {} ({})", report.target.name, report.target.path);
    for (label, edges) in [
        ("Incoming", &report.incoming),
        ("Outgoing", &report.outgoing),
    ] {
        let _ = write!(text, "\n{label}  {} links", edges.len());
        for edge in edges {
            let _ = write!(
                text,
                "\n  {} → {}  {} [{}] {}:{}",
                edge.from.name,
                edge.to.name,
                edge.relation.label(),
                edge.confidence,
                edge.evidence.path,
                edge.evidence.line()
            );
        }
    }
    if !report.unknown.is_empty() {
        let _ = write!(text, "\nUnknown  {} dependencies", report.unknown.len());
        for item in &report.unknown {
            let _ = write!(
                text,
                "\n  {}:{}  {}",
                item.evidence.path,
                item.evidence.line(),
                item.reason
            );
        }
    }
    for limitation in &report.coverage {
        let _ = write!(text, "\n{limitation}");
    }
    if report.truncated {
        let _ = write!(text, "\nResults reached the output limit.");
    }
    Ok(Response::new(crate::json_value(report)?, text))
}

pub fn handle(
    command: RepoCommand,
    paths: &ProjectPaths,
    config: &Config,
) -> Result<Response, Failure> {
    match command {
        RepoCommand::Index { refresh } => {
            let update = repository_index::update(paths, config, refresh)?;
            let mut text = status_text(&update.status);
            let changes = &update.changes;
            let _ = write!(
                text,
                "\n{} written, {} reused, {} removed",
                changes.written, changes.reused, changes.removed
            );
            Ok(Response::new(crate::json_value(update)?, text))
        }
        RepoCommand::Status => {
            let status = repository_index::status(paths, config)?;
            let text = status_text(&status);
            Ok(Response::new(crate::json_value(status)?, text))
        }
        RepoCommand::Map { depth } => {
            let map = repository_index::map(paths, config, depth)?;
            let mut text = status_text(&map.status);
            for (path, count) in &map.directories {
                let _ = write!(text, "\n  {path}  ({count} files)");
            }
            for (path, manifest) in &map.manifests {
                let _ = write!(text, "\n  {path}");
                if let Some(package) = &manifest.package {
                    let _ = write!(text, "  ({package})");
                }
            }
            Ok(Response::new(crate::json_value(map)?, text))
        }
    }
}

fn status_text(status: &IndexStatus) -> String {
    let mut text = format!(
        "Repository  {:?}\nIndex  {} ({} eligible files)\nGit HEAD  {}\nSupported files  {}",
        status.project,
        status.state,
        status.files,
        status.head.as_deref().unwrap_or("unborn"),
        if status.dirty { "changed" } else { "clean" },
    );
    if !status.toolchains.is_empty() {
        let names: Vec<_> = status.toolchains.iter().copied().collect();
        let _ = write!(text, "\nToolchains  {}", names.join(", "));
    }
    text
}
