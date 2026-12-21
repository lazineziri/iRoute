use iroute_app::{EffectiveConfig, ProjectPaths, execution};
use iroute_core::Approval;

use crate::{Failure, Response, patch_preview_text, report_response, terminal_confirmation};

const INSTRUCTION: &str = "Type 'apply' to approve this exact patch, or press Enter to cancel. ";

pub fn apply(
    paths: &ProjectPaths,
    load: impl Fn() -> Result<EffectiveConfig, Failure>,
    plan_id: Option<&str>,
    approval: Option<Approval>,
    non_interactive: bool,
    progress: impl Fn(&str),
) -> Result<Response, Failure> {
    terminal_confirmation::require_terminal(
        non_interactive,
        "Patch application needs terminal approval. Use 'iroute apply --preview' for a read-only preview.",
    )?;
    let preview = execution::prepare_patch(paths, &load()?.config, plan_id, approval)?;
    let confirmed =
        terminal_confirmation::confirm(&patch_preview_text(&preview), INSTRUCTION, "apply")?;
    if !confirmed {
        return Err(Failure::new(
            4,
            "approval_declined",
            "Patch approval declined.",
        ));
    }
    report_response(execution::apply_patch(
        paths,
        &load()?.config,
        &preview,
        approval,
        progress,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_is_explicit_and_displays_the_reviewed_diff() {
        for (input, accepted) in [
            ("apply\n", true),
            ("yes\n", false),
            ("\n", false),
            ("", false),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                terminal_confirmation::prompt(
                    "--- a/notes.txt\n+++ b/notes.txt\n",
                    INSTRUCTION,
                    "apply",
                    &mut input.as_bytes(),
                    &mut output
                )
                .unwrap(),
                accepted
            );
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .contains("+++ b/notes.txt\n")
            );
        }
    }
}
