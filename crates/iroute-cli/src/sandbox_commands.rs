use iroute_app::{
    EffectiveConfig, ProjectPaths,
    execution::{self, CargoTestPreview},
};
use iroute_core::{Approval, Config};
use serde_json::json;

use crate::{Failure, Response, json_value, report_response, terminal_confirmation};

pub fn preview(
    paths: &ProjectPaths,
    config: &Config,
    image: Option<&str>,
) -> Result<Response, Failure> {
    let preview = execution::prepare_cargo_test(paths, config, image_id(image)?)?;
    let text = format!(
        "{}\nPreview only. The container was not started.",
        summary(&preview)
    );
    Ok(Response::new(
        json!({"dry_run": true, "valid": true, "preview": json_value(&preview)?}),
        text,
    ))
}

pub fn run(
    paths: &ProjectPaths,
    load: impl Fn() -> Result<EffectiveConfig, Failure>,
    goal: &str,
    image: Option<&str>,
    approval: Option<Approval>,
    non_interactive: bool,
    progress: impl Fn(&str),
) -> Result<Response, Failure> {
    terminal_confirmation::require_terminal(
        non_interactive,
        "Cargo sandbox execution needs terminal approval. Use 'iroute tools test cargo-test --dry-run' to inspect it.",
    )?;
    let config = load()?.config;
    if config.security.approval == Approval::Never || approval == Some(Approval::Never) {
        return Err(Failure::new(
            4,
            "policy_denied",
            "The current policy disallows approving Cargo sandbox execution.",
        ));
    }
    let preview = execution::prepare_cargo_test(paths, &config, image_id(image)?)?;
    if !terminal_confirmation::confirm(
        &summary(&preview),
        "Type 'test' to approve this sandbox command, or press Enter to cancel. ",
        "test",
    )? {
        return Err(Failure::new(
            4,
            "approval_declined",
            "Cargo sandbox approval declined.",
        ));
    }
    report_response(execution::run_cargo_test(
        paths,
        &load()?.config,
        goal,
        &preview,
        approval,
        progress,
    )?)
}

fn image_id(image: Option<&str>) -> Result<&str, Failure> {
    image.ok_or_else(|| {
        Failure::invalid_arguments(
            "Cargo test requires --image with the full ID of a trusted local Rust image.",
        )
    })
}

fn summary(preview: &CargoTestPreview) -> String {
    format!(
        "Cargo sandbox\n{}\nImage {}\nSource SHA-256 {} across {} selected files ({} excluded)\nRead-only source and container root. Writable temporary directory. Network isolated.\nCargo build scripts and tests can execute inside the container for up to {} seconds.",
        preview.command.join(" "),
        preview.image,
        preview.snapshot_sha256,
        preview.files.len(),
        preview.excluded_files,
        preview.timeout_seconds
    )
}
