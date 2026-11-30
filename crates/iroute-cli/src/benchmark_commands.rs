use std::fmt::Write as _;

use iroute_app::{
    EffectiveConfig, ProjectPaths,
    execution::benchmark::{self, Aggregate, BenchmarkRequest},
};

use crate::{Failure, Response, grammar::Benchmark, json_value};

pub fn handle(
    command: Benchmark,
    paths: &ProjectPaths,
    load: impl Fn() -> Result<EffectiveConfig, Failure>,
    progress: impl Fn(&str),
) -> Result<Response, Failure> {
    match command {
        Benchmark::Run {
            suite,
            profiles,
            repeat,
            model,
        } => {
            let result = benchmark::run(
                paths,
                &load()?.config,
                BenchmarkRequest {
                    suite: &suite,
                    profiles: &profiles,
                    repetitions: repeat,
                    model: model.as_deref(),
                },
                progress,
            )?;
            let mut text = format!(
                "Saved benchmark {}\n{}",
                result.report.id,
                result.artifact_path.display()
            );
            if result.report.revision_stable {
                append_summary(&mut text, &result.aggregates);
            } else {
                text.push_str("\nThe model revision became unstable during evaluation. The report is ineligible for comparison.");
            }
            Ok(Response::new(json_value(result)?, text))
        }
        Benchmark::Compare { run_id_a, run_id_b } => {
            let ids = run_id_a.as_deref().zip(run_id_b.as_deref());
            let result = benchmark::compare(paths, ids)?;
            let mut text = format!("Benchmark {}", result.first_id);
            append_summary(&mut text, &result.first);
            let _ = write!(text, "\n\nBenchmark {}", result.second_id);
            append_summary(&mut text, &result.second);
            Ok(Response::new(json_value(result)?, text))
        }
    }
}

fn append_summary(text: &mut String, aggregates: &[Aggregate]) {
    for item in aggregates {
        let timing = match (item.p50_ms, item.p95_ms) {
            (Some(p50), Some(p95)) => format!("p50 {p50} ms, p95 {p95} ms"),
            _ => "latency unavailable".into(),
        };
        let calls = item
            .inference_calls
            .map_or_else(|| "unknown".into(), |value| value.to_string());
        let _ = write!(
            text,
            "\n{:?} {}  {}/{} verified  {timing}  {calls} inference calls",
            item.profile, item.arm, item.verified, item.samples
        );
    }
}
