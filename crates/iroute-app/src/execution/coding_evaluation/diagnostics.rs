use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::sandbox::{CargoStreams, LogDigest};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Test {
    Passed,
    Failed,
    Ignored,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CheckStatus {
    Completed,
    BuildFailed,
    NoTests,
    Incomplete,
    Unavailable,
}

#[derive(Serialize)]
pub(super) struct Check {
    pub command: &'static [&'static str],
    pub snapshot_sha256: String,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub status: CheckStatus,
    pub error_code: Option<&'static str>,
    pub stdout: Option<LogDigest>,
    pub stderr: Option<LogDigest>,
    pub test_count: usize,
    pub failed_count: usize,
    pub failing_tests: Vec<String>,
    pub compiler_codes: Vec<String>,
    #[serde(skip)]
    pub tests: BTreeMap<String, Test>,
}

impl Check {
    pub fn unavailable(
        command: &'static [&'static str],
        snapshot_sha256: String,
        elapsed_ms: u64,
        error: &'static str,
    ) -> Self {
        Self {
            command,
            snapshot_sha256,
            elapsed_ms,
            exit_code: None,
            status: CheckStatus::Unavailable,
            error_code: Some(error),
            stdout: None,
            stderr: None,
            test_count: 0,
            failed_count: 0,
            failing_tests: Vec::new(),
            compiler_codes: Vec::new(),
            tests: BTreeMap::new(),
        }
    }

    pub fn observe(
        command: &'static [&'static str],
        snapshot_sha256: String,
        elapsed_ms: u64,
        streams: CargoStreams,
    ) -> Self {
        let tests = std::str::from_utf8(&streams.stdout)
            .ok()
            .and_then(test_results);
        let stderr = std::str::from_utf8(&streams.stderr).unwrap_or_default();
        let compiler_codes = stderr
            .lines()
            .filter_map(|line| {
                let code = line.strip_prefix("error[")?.split_once(']')?.0;
                let digits = code.strip_prefix('E')?;
                (digits.len() == 4 && digits.bytes().all(|byte| byte.is_ascii_digit()))
                    .then_some(code)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .take(12)
            .map(str::to_owned)
            .collect();
        let compile_failed = stderr
            .lines()
            .any(|line| line.starts_with("error: could not compile "));
        let output = streams.summaries();
        let mut check =
            Self::unavailable(command, snapshot_sha256, elapsed_ms, "cargo_unavailable");
        check.exit_code = Some(output.exit_code);
        check.stderr = Some(output.stderr);
        check.compiler_codes = compiler_codes;
        let complete_output = !output.stdout.truncated;
        check.stdout = Some(output.stdout);
        check.error_code = None;
        check.status = match (output.exit_code, tests) {
            (101, _) if compile_failed => CheckStatus::BuildFailed,
            (0 | 101, Some(tests)) if complete_output => {
                check.test_count = tests
                    .values()
                    .filter(|&&result| result != Test::Ignored)
                    .count();
                check.failed_count = tests
                    .values()
                    .filter(|&&result| result == Test::Failed)
                    .count();
                check.failing_tests = tests
                    .iter()
                    .filter(|(_, result)| **result == Test::Failed)
                    .take(10)
                    .map(|(name, _)| name.clone())
                    .collect();
                check.tests = tests;
                if check.test_count == 0 && output.exit_code == 0 {
                    CheckStatus::NoTests
                } else if check.test_count > 0
                    && (output.exit_code == 0) == (check.failed_count == 0)
                {
                    CheckStatus::Completed
                } else {
                    CheckStatus::Incomplete
                }
            }
            (0 | 101, _) => CheckStatus::Incomplete,
            _ => CheckStatus::Unavailable,
        };
        check
    }
}

fn test_results(stdout: &str) -> Option<BTreeMap<String, Test>> {
    let mut tests = BTreeMap::new();
    let mut current: Option<(usize, [usize; 3])> = None;
    let mut suites = 0;
    for line in stdout.lines() {
        if let Some(result) = line.strip_prefix("test result: ") {
            let (declared, expected) = current.take()?;
            let mut counts = result.split_once(". ")?.1.split("; ");
            let summary: [usize; 3] = [
                counts.next()?.strip_suffix(" passed")?.parse().ok()?,
                counts.next()?.strip_suffix(" failed")?.parse().ok()?,
                counts.next()?.strip_suffix(" ignored")?.parse().ok()?,
            ];
            if expected != summary
                || summary.iter().sum::<usize>() != declared
                || counts.next()? != "0 measured"
            {
                return None;
            }
            suites += 1;
        } else if let Some(running) = line.strip_prefix("running ")
            && let Some(count) = running
                .strip_suffix(" tests")
                .or_else(|| running.strip_suffix(" test"))
        {
            if current.replace((count.parse().ok()?, [0; 3])).is_some() {
                return None;
            }
        } else if let Some(test) = line.strip_prefix("test ") {
            let (_, counts) = current.as_mut()?;
            let (name, result) = test.rsplit_once(" ... ")?;
            let (index, status) = match result.split(',').next()? {
                "ok" => (0, Test::Passed),
                "FAILED" => (1, Test::Failed),
                "ignored" => (2, Test::Ignored),
                _ => return None,
            };
            let name = name.split_once(" (line ").map_or(name, |(name, _)| name);
            if name.is_empty()
                || name.len() > 160
                || name.chars().any(char::is_control)
                || super::super::likely_secret(name)
                || tests.len() >= 1024
                || tests.insert(name.to_owned(), status).is_some()
            {
                return None;
            }
            counts[index] += 1;
        }
    }
    (suites > 0 && current.is_none()).then_some(tests)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_complete_unambiguous_cargo_test_results() {
        let transcript = "running 2 tests\ntest required ... ok\ntest other ... ignored, slow\n\ntest result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n";
        let result = test_results(transcript).unwrap();
        assert_eq!(result["required"], Test::Passed);
        assert_eq!(result["other"], Test::Ignored);
        assert!(test_results(&format!("{transcript}{transcript}")).is_none());
        assert!(test_results(&transcript.replace("1 ignored", "2 ignored")).is_none());
        assert!(test_results("running 1 test\ntest required ... ok\n").is_none());
    }
}
