use std::time::Duration;

use iroute_app::{ProjectPaths, execution::cache};
use iroute_core::Config;
use serde_json::json;

use crate::{Failure, Response, grammar::Cache, json_value, terminal_confirmation};

pub fn handle(
    command: Cache,
    paths: &ProjectPaths,
    config: &Config,
    non_interactive: bool,
) -> Result<Response, Failure> {
    match command {
        Cache::Stats => {
            let stats = cache::stats(paths, config)?;
            let text = format!(
                "Project cache\n{} entries, {} eligible by policy and age\n{} referenced artifact bytes\nTTL {} seconds",
                stats.stats.entries,
                stats.stats.active_entries,
                stats.stats.artifact_bytes,
                stats.ttl_seconds
            );
            Ok(Response::new(json_value(stats)?, text))
        }
        Cache::Inspect { cache_key } => {
            let record = cache::inspect(paths, config, &cache_key)?;
            let text = format!(
                "Cache entry {}\nOrigin run {}\nEligible by policy and age {}\n{} referenced artifact bytes",
                record.entry.key, record.entry.run_id, record.active, record.entry.artifact_bytes
            );
            Ok(Response::new(json_value(record)?, text))
        }
        Cache::Prune {
            older_than,
            dry_run,
        } => {
            let scope = cache::prune_scope(
                config,
                older_than.as_deref().map(parse_duration).transpose()?,
            )?;
            let planned = cache::prune(paths, scope, true)?;
            if dry_run {
                return Ok(Response::new(
                    json!({"entries": planned, "dry_run": true}),
                    format!("{planned} cache entries qualify for pruning."),
                ));
            }
            if planned == 0 {
                return Ok(Response::new(
                    json!({"entries": 0, "dry_run": false}),
                    "No cache entries qualify for pruning.",
                ));
            }
            terminal_confirmation::require_terminal(
                non_interactive,
                "Cache pruning needs terminal confirmation. Use 'iroute cache prune --dry-run' to inspect it.",
            )?;
            if !terminal_confirmation::confirm(
                &format!(
                    "Prune eligible cache references from this project. {planned} currently match."
                ),
                "Type 'prune' to confirm, or press Enter to cancel. ",
                "prune",
            )? {
                return Err(Failure::new(
                    4,
                    "approval_declined",
                    "Cache pruning was cancelled.",
                ));
            }
            let removed = cache::prune(paths, scope, false)?;
            Ok(Response::new(
                json!({"entries": removed, "dry_run": false}),
                format!("Pruned {removed} cache references."),
            ))
        }
    }
}

fn parse_duration(text: &str) -> Result<Duration, Failure> {
    let invalid =
        || Failure::invalid_arguments("Use a whole-number age with s, m, h, or d, such as 30d.");
    let (number, unit) = text
        .split_at_checked(text.len().saturating_sub(1))
        .ok_or_else(invalid)?;
    let multiplier = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(invalid()),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(multiplier))
        .map(Duration::from_secs)
        .ok_or_else(invalid)
}
