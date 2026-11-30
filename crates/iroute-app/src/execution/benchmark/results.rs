use std::{
    fs, io,
    path::{Path, PathBuf},
};

use iroute_core::{Effort, Profile};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution_files::{
        check_state_directory, digest, ensure_state_directory, report_bytes, report_hash,
        write_once,
    },
};

use super::{
    super::{RunError, json_digest, pretty_json, root_name, state_path},
    suite::Grade,
};

const REPORT_VERSION: u8 = 1;
const HISTORY_LIMIT: usize = 2048;

#[derive(Deserialize, Serialize)]
pub struct BenchmarkReport {
    pub schema_version: u8,
    pub id: String,
    pub project_id: String,
    pub suite_sha256: String,
    pub configuration_sha256: String,
    pub model: String,
    pub model_revision: String,
    pub revision_stable: bool,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub effort: Effort,
    pub profiles: Vec<Profile>,
    pub repetitions: u8,
    pub trials: Vec<Trial>,
}

#[derive(Deserialize, Serialize)]
pub struct Trial {
    pub case_id: String,
    pub source_sha256: String,
    pub profile: Profile,
    pub repetition: u8,
    pub direct_first: bool,
    pub direct: Sample,
    pub cold: Sample,
    pub warm: Sample,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Sample {
    pub elapsed_ms: Option<u64>,
    pub inference_calls: Option<u8>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub grade: Option<Grade>,
    pub error: Option<String>,
}

impl Sample {
    pub fn verified(&self) -> bool {
        self.error.is_none() && self.grade.as_ref().is_some_and(Grade::passed)
    }
}

#[derive(Serialize)]
pub struct Aggregate {
    pub profile: Profile,
    pub arm: &'static str,
    pub samples: usize,
    pub verified: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub inference_calls: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[derive(Serialize)]
pub struct BenchmarkOutcome {
    pub report: BenchmarkReport,
    pub aggregates: Vec<Aggregate>,
    pub artifact_path: PathBuf,
    pub artifact_sha256: String,
}

#[derive(Serialize)]
pub struct BenchmarkComparison {
    pub first_id: String,
    pub second_id: String,
    pub first: Vec<Aggregate>,
    pub second: Vec<Aggregate>,
}

#[derive(Deserialize, Serialize)]
struct SavedReport {
    sha256: String,
    report: BenchmarkReport,
}

pub(super) fn report_id(started_ms: u64) -> String {
    format!("bench-{started_ms:013}-{}", Uuid::new_v4())
}

pub(super) fn publish(
    paths: &ProjectPaths,
    report: BenchmarkReport,
) -> Result<BenchmarkOutcome, RunError> {
    let directory = directory(paths)?;
    ensure_state_directory(directory.parent().ok_or_else(invalid_report)?)?;
    ensure_state_directory(&directory)?;
    let artifact_path = directory.join(format!("{}.json", report.id));
    let saved = SavedReport {
        sha256: json_digest(&report)?,
        report,
    };
    let bytes = pretty_json(&saved)?;
    let artifact_sha256 = digest(&bytes);
    write_once(&artifact_path, &bytes)?;
    if report_hash(&artifact_path)?.as_deref() != Some(artifact_sha256.as_str()) {
        return Err(invalid_report());
    }
    Ok(BenchmarkOutcome {
        aggregates: summarize(&saved.report),
        report: saved.report,
        artifact_path,
        artifact_sha256,
    })
}

pub fn compare(
    paths: &ProjectPaths,
    ids: Option<(&str, &str)>,
) -> Result<BenchmarkComparison, RunError> {
    let directory = directory(paths)?;
    let missing = || {
        RunError::invalid(
            "benchmark_not_found",
            "This project needs two saved benchmark reports for comparison.",
        )
    };
    if !directory
        .try_exists()
        .map_err(|_| RunError::io("Could not inspect benchmark history."))?
    {
        return Err(missing());
    }
    check_state_directory(&directory)?;
    let latest;
    let (first, second) = match ids {
        Some(ids) => ids,
        None => {
            latest = latest_two(&directory)?;
            match latest.as_slice() {
                [latest, previous] => (previous.as_str(), latest.as_str()),
                _ => return Err(missing()),
            }
        }
    };
    let first = load(&directory, first, paths)?;
    let second = load(&directory, second, paths)?;
    if !first.revision_stable
        || !second.revision_stable
        || first.suite_sha256 != second.suite_sha256
        || first.configuration_sha256 != second.configuration_sha256
        || first.model != second.model
        || first.model_revision != second.model_revision
        || first.profiles != second.profiles
        || first.repetitions != second.repetitions
        || first.os != second.os
        || first.arch != second.arch
    {
        return Err(RunError::invalid(
            "benchmark_incomparable",
            "Choose reports with matching fixtures, model revision, benchmark settings and platform.",
        ));
    }
    Ok(BenchmarkComparison {
        first: summarize(&first),
        second: summarize(&second),
        first_id: first.id,
        second_id: second.id,
    })
}

fn directory(paths: &ProjectPaths) -> Result<PathBuf, RunError> {
    let artifacts = state_path(paths)?.with_file_name("artifacts");
    match artifacts.symlink_metadata() {
        Ok(_) => check_state_directory(&artifacts)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(RunError::io(
                "Could not inspect the benchmark artifact directory.",
            ));
        }
    }
    Ok(artifacts.join("benchmarks"))
}

fn latest_two(directory: &Path) -> Result<Vec<String>, RunError> {
    let entries =
        fs::read_dir(directory).map_err(|_| RunError::io("Could not list benchmark history."))?;
    let mut ids = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= HISTORY_LIMIT {
            return Err(RunError::invalid(
                "benchmark_history_too_large",
                "Select two benchmark IDs explicitly for this project.",
            ));
        }
        let entry = entry.map_err(|_| RunError::io("Could not read benchmark history."))?;
        if let Some(name) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|name| valid_id(name))
        {
            ids.push(name.to_owned());
        }
    }
    ids.sort_unstable_by(|left, right| right.cmp(left));
    ids.truncate(2);
    Ok(ids)
}

fn load(directory: &Path, id: &str, paths: &ProjectPaths) -> Result<BenchmarkReport, RunError> {
    if !valid_id(id) {
        return Err(RunError::invalid(
            "invalid_benchmark_id",
            "Provide a valid iRoute benchmark ID.",
        ));
    }
    let path = directory.join(format!("{id}.json"));
    let bytes = report_bytes(&path)?.ok_or_else(|| {
        RunError::invalid(
            "benchmark_not_found",
            "This project has no saved report with that benchmark ID.",
        )
    })?;
    let record: SavedReport = serde_json::from_slice(&bytes).map_err(|_| invalid_report())?;
    if record.report.id != id
        || record.report.project_id != digest(root_name(paths)?.as_bytes())
        || record.report.schema_version != REPORT_VERSION
        || json_digest(&record.report)? != record.sha256
    {
        return Err(invalid_report());
    }
    Ok(record.report)
}

fn valid_id(id: &str) -> bool {
    let Some((time, uuid)) = id.strip_prefix("bench-").and_then(|id| id.split_once('-')) else {
        return false;
    };
    time.len() == 13
        && time.bytes().all(|byte| byte.is_ascii_digit())
        && Uuid::parse_str(uuid).is_ok_and(|parsed| parsed.to_string() == uuid)
}

fn invalid_report() -> RunError {
    RunError::recovery(
        "invalid_benchmark_report",
        "A saved benchmark report failed its integrity check.",
    )
}

fn summarize(report: &BenchmarkReport) -> Vec<Aggregate> {
    let mut result = Vec::new();
    for profile in &report.profiles {
        let trials: Vec<_> = report
            .trials
            .iter()
            .filter(|trial| trial.profile == *profile)
            .collect();
        result.push(aggregate(
            *profile,
            "direct",
            trials.iter().map(|trial| &trial.direct).collect(),
        ));
        result.push(aggregate(
            *profile,
            "cold",
            trials.iter().map(|trial| &trial.cold).collect(),
        ));
        result.push(aggregate(
            *profile,
            "warm",
            trials.iter().map(|trial| &trial.warm).collect(),
        ));
    }
    result
}

fn aggregate(profile: Profile, arm: &'static str, samples: Vec<&Sample>) -> Aggregate {
    let mut durations: Vec<_> = samples
        .iter()
        .filter(|sample| sample.verified())
        .filter_map(|sample| sample.elapsed_ms)
        .collect();
    durations.sort_unstable();
    let percentile = |percent: usize| {
        durations
            .get((durations.len() * percent).div_ceil(100).saturating_sub(1))
            .copied()
    };
    Aggregate {
        profile,
        arm,
        samples: samples.len(),
        verified: samples.iter().filter(|sample| sample.verified()).count(),
        p50_ms: percentile(50),
        p95_ms: percentile(95),
        inference_calls: total(
            samples
                .iter()
                .map(|sample| sample.inference_calls.map(u64::from)),
        ),
        input_tokens: total(samples.iter().map(|sample| sample.input_tokens)),
        output_tokens: total(samples.iter().map(|sample| sample.output_tokens)),
    }
}

fn total(mut values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values.try_fold(0u64, |sum, value| sum.checked_add(value?))
}
