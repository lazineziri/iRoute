use std::{io, time::Duration};

use iroute_core::{
    Config, OutputFormat, SensitivePolicy,
    report::{CacheHit, ModelExecutor},
};
use iroute_storage::{CacheAdmission, CacheEntry, CachePrune, CacheStats, CacheWrite, Store};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    ProjectPaths,
    execution_files::{check_state_directory, digest, report_bytes},
    routing::{Adapter, OLLAMA_ENDPOINT},
};

use super::{
    ReportRun, RunError, json_digest, likely_secret, now_ms, open_store,
    recovery::{artifact_directories, artifact_name, valid_run_id},
    root_name, state_path,
};

const CACHE_VERSION: &str = "verified-json-report/v1";
const REVISION_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) enum UsageRecord {
    Fresh(Option<CacheAdmission>),
    Reused(CacheHit),
}

pub(super) struct Identity {
    key: String,
    revision: String,
}

impl ReportRun<'_> {
    pub(super) fn cache_identity(
        &self,
        adapter: &Adapter,
        executor: &ModelExecutor,
        action: &str,
    ) -> Result<Option<Identity>, RunError> {
        if !enabled(self.config)
            || self.sources.repository.is_some()
            || self.sources.files.len() != 1
            || self.review_slot().is_some()
        {
            return Ok(None);
        }
        let Some(revision) = self.lookup_revision(adapter, &executor.model) else {
            return Ok(None);
        };
        let endpoint = self
            .config
            .providers
            .get(&executor.provider)
            .and_then(|provider| provider.endpoint.as_deref())
            .unwrap_or(OLLAMA_ENDPOINT);
        let key = json_digest(&(
            CACHE_VERSION,
            &self.plan.project_id,
            &self.sources.references(),
            endpoint,
            &revision,
            action,
            &self.config.execution,
            &self.config.security,
            &self.config.context,
            &self.config.reporting,
            self.budget.max_model_calls,
            self.budget.max_total_tokens,
            self.budget.max_api_cost_usd,
            self.budget.max_wall_time_seconds,
        ))?;
        Ok(Some(Identity { key, revision }))
    }

    pub(super) fn cached_draft(
        &self,
        store: &Store,
        identity: &Identity,
        executor: &ModelExecutor,
    ) -> Result<Option<(String, ModelExecutor, CacheHit)>, RunError> {
        let now = now_ms()?;
        let Some(origin) = store.cache_lookup(&self.plan.project_id, &identity.key, now)? else {
            return Ok(None);
        };
        if !active(self.config, &origin.entry, now)
            || !valid_run_id(&origin.entry.run_id)
            || !valid_key(&origin.artifact_sha256)
        {
            return Ok(None);
        }
        let expected = artifact_name(
            &origin.entry.run_id,
            &origin.artifact_sha256,
            OutputFormat::Json,
        );
        if origin.artifact_path != expected
            || artifact_directories(self.paths, &origin.entry.run_id)
                .iter()
                .any(|path| check_state_directory(path).is_err())
        {
            return Ok(None);
        }
        let Ok(Some(bytes)) = report_bytes(&self.paths.root.join(expected)) else {
            return Ok(None);
        };
        if bytes.len() as u64 != origin.entry.artifact_bytes
            || digest(&bytes) != origin.artifact_sha256
        {
            return Ok(None);
        }
        let Ok(report) = serde_json::from_slice::<Value>(&bytes) else {
            return Ok(None);
        };
        let Ok(cached_executor) =
            serde_json::from_value::<ModelExecutor>(report["executor"].clone())
        else {
            return Ok(None);
        };
        let source = &self.sources.files[0].source;
        let path = if self.config.reporting.redact_paths {
            "input"
        } else {
            &source.path
        };
        if report["schema_version"] != 1
            || report["run_id"] != origin.entry.run_id
            || report["plan_id"] != origin.plan_id
            || report["goal"] != self.plan.goal
            || report["source"]["sha256"] != source.sha256
            || report["source"]["path"] != path
            || report["verification"]["passed"] != true
            || cached_executor.kind != executor.kind
            || cached_executor.provider != executor.provider
            || cached_executor.slot != executor.slot
            || !same_model(&executor.model, &cached_executor.model)
            || !report["cache"].is_null()
        {
            return Ok(None);
        }
        let draft = json!({"summary": report["summary"], "points": report["points"], "evidence": report["evidence"]}).to_string();
        if likely_secret(&draft)
            || self.sources.verify(&draft).is_err()
            || !active(self.config, &origin.entry, now_ms()?)
        {
            return Ok(None);
        }
        Ok(Some((
            draft,
            cached_executor,
            CacheHit {
                key: identity.key.clone(),
                origin_run_id: origin.entry.run_id,
            },
        )))
    }

    pub(super) fn cache_admission(
        &self,
        identity: Identity,
        adapter: &Adapter,
        requested: &str,
        executor: &ModelExecutor,
        content: &str,
    ) -> Result<Option<CacheAdmission>, RunError> {
        if likely_secret(content)
            || !same_model(requested, &executor.model)
            || self.lookup_revision(adapter, requested).as_deref()
                != Some(identity.revision.as_str())
        {
            return Ok(None);
        }
        let observed_ms = now_ms()?;
        Ok(Some(CacheAdmission {
            key: identity.key,
            observed_ms,
            expires_ms: deadline(self.config, observed_ms),
        }))
    }

    fn lookup_revision(&self, adapter: &Adapter, model: &str) -> Option<String> {
        let Adapter::Ollama(ollama) = adapter else {
            return None;
        };
        ollama
            .revision(model, self.time_remaining().ok()?.min(REVISION_TIMEOUT))
            .ok()
            .flatten()
    }
}

fn same_model(requested: &str, actual: &str) -> bool {
    requested == actual || format!("{requested}:latest") == actual
}

fn deadline(config: &Config, created_ms: u64) -> u64 {
    created_ms
        .saturating_add(ttl_ms(config))
        .min(i64::MAX as u64)
}

fn ttl_ms(config: &Config) -> u64 {
    config.cache.ttl_seconds.saturating_mul(1000)
}

fn enabled(config: &Config) -> bool {
    config.cache.enabled
        && config.cache.ttl_seconds > 0
        && !matches!(config.cache.sensitive_policy, SensitivePolicy::Disabled)
        && config.reporting.output_format == OutputFormat::Json
}

fn active(config: &Config, entry: &CacheEntry, now: u64) -> bool {
    enabled(config)
        && entry.created_ms <= now
        && now < entry.expires_ms.min(deadline(config, entry.created_ms))
}

pub(super) fn cache_write<'a>(
    config: &Config,
    project_id: &'a str,
    admission: Option<&'a CacheAdmission>,
    bytes: usize,
) -> Result<Option<CacheWrite<'a>>, RunError> {
    let Some(admission) = admission.filter(|record| enabled(config) && valid_key(&record.key))
    else {
        return Ok(None);
    };
    Ok(Some(CacheWrite {
        admission,
        project_id,
        artifact_bytes: bytes,
        now_ms: now_ms()?,
        expires_ms: admission
            .expires_ms
            .min(deadline(config, admission.observed_ms)),
        max_bytes: config
            .cache
            .max_size_mb
            .saturating_mul(1024 * 1024)
            .min(i64::MAX as u64) as i64,
    }))
}

#[derive(Serialize)]
pub struct ProjectCacheStats {
    pub enabled: bool,
    pub ttl_seconds: u64,
    pub max_size_mb: u64,
    #[serde(flatten)]
    pub stats: CacheStats,
}

pub fn stats(paths: &ProjectPaths, config: &Config) -> Result<ProjectCacheStats, RunError> {
    let now = now_ms()?;
    let mut stats = match read_store(paths)? {
        Some(store) => {
            store.cache_stats(&project_id(paths)?, now, now.checked_sub(ttl_ms(config)))?
        }
        None => CacheStats::default(),
    };
    let enabled = enabled(config);
    if !enabled {
        stats.active_entries = 0;
    }
    Ok(ProjectCacheStats {
        enabled,
        ttl_seconds: config.cache.ttl_seconds,
        max_size_mb: config.cache.max_size_mb,
        stats,
    })
}

#[derive(Serialize)]
pub struct ProjectCacheEntry {
    #[serde(flatten)]
    pub entry: CacheEntry,
    pub active: bool,
}

pub fn inspect(
    paths: &ProjectPaths,
    config: &Config,
    key: &str,
) -> Result<ProjectCacheEntry, RunError> {
    if !valid_key(key) {
        return Err(RunError::invalid(
            "invalid_cache_key",
            "Provide a full hexadecimal cache key.",
        ));
    }
    let missing = || {
        RunError::invalid(
            "cache_entry_not_found",
            "No cache entry with that key exists in this project.",
        )
    };
    let store = read_store(paths)?.ok_or_else(missing)?;
    let entry = store
        .cache_entry(&project_id(paths)?, key)?
        .ok_or_else(missing)?;
    Ok(ProjectCacheEntry {
        active: active(config, &entry, now_ms()?),
        entry,
    })
}

pub fn prune_scope(config: &Config, older_than: Option<Duration>) -> Result<CachePrune, RunError> {
    let now = now_ms()?;
    Ok(match older_than {
        Some(age) => CachePrune {
            expires_through: None,
            created_through: now.checked_sub(super::ms(age)),
        },
        None => CachePrune {
            expires_through: Some(now),
            created_through: now.checked_sub(ttl_ms(config)),
        },
    })
}

pub fn prune(paths: &ProjectPaths, scope: CachePrune, dry_run: bool) -> Result<u64, RunError> {
    let Some(store) = read_store(paths)? else {
        return Ok(0);
    };
    let project = project_id(paths)?;
    let count = store.cache_prune(&project, scope, true)?;
    if dry_run || count == 0 {
        return Ok(count);
    }
    Ok(open_store(paths)?.cache_prune(&project, scope, false)?)
}

fn project_id(paths: &ProjectPaths) -> Result<String, RunError> {
    Ok(digest(root_name(paths)?.as_bytes()))
}

fn read_store(paths: &ProjectPaths) -> Result<Option<Store>, RunError> {
    match paths.project.with_file_name("state.db").symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(RunError::io("Could not inspect the local cache state.")),
        Ok(_) => Ok(Some(Store::open_read_only(&state_path(paths)?)?)),
    }
}

fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
