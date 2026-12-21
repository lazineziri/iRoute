use std::io::{self, BufRead, IsTerminal, Write};

use iroute_app::{
    ProjectPaths,
    execution::{RunCandidate, project_runs},
};

use crate::Failure;

pub fn select(paths: &ProjectPaths, non_interactive: bool) -> Result<String, Failure> {
    let runs = project_runs(paths)?;
    let mut candidates = runs.interrupted;
    match candidates.as_slice() {
        [] if runs.has_active_run => {
            return Err(Failure::new(
                7,
                "run_active",
                "A run is still active in this project.",
            ));
        }
        [] => {
            return Err(Failure::new(
                7,
                "no_interrupted_runs",
                "No interrupted runs were found in this project.",
            ));
        }
        [_] => return Ok(candidates.remove(0).run_id),
        _ => {}
    }

    for candidate in &mut candidates {
        candidate.goal = preview(&candidate.goal);
        candidate.started_at = preview(&candidate.started_at);
    }
    let stdin = io::stdin();
    let stderr = io::stderr();
    if non_interactive || !stdin.is_terminal() || !stderr.is_terminal() {
        let mut failure = Failure::new(
            7,
            "resume_selection_required",
            "Several runs were interrupted in this project. Run 'iroute resume <run-id>' with an ID from the list.",
        );
        failure.candidates = candidates;
        return Err(failure);
    }

    let selected = prompt(&candidates, &mut stdin.lock(), &mut stderr.lock())
        .map_err(|_| Failure::new(8, "io_error", "Could not read the run selection."))?;
    match selected {
        Some(index) => Ok(candidates.swap_remove(index).run_id),
        None => Err(Failure::new(
            7,
            "resume_selection_cancelled",
            "Run selection cancelled.",
        )),
    }
}

fn prompt(
    candidates: &[RunCandidate],
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<Option<usize>> {
    writeln!(output, "Interrupted runs in this project")?;
    for (index, candidate) in candidates.iter().enumerate() {
        writeln!(
            output,
            "  {}. {} ({})",
            index + 1,
            candidate.goal,
            candidate.started_at
        )?;
    }
    let mut answer = String::new();
    loop {
        write!(output, "Enter a run number, or press Enter to cancel. ")?;
        output.flush()?;
        answer.clear();
        if input.read_line(&mut answer)? == 0 || answer.trim().is_empty() {
            return Ok(None);
        }
        if let Ok(number) = answer.trim().parse::<usize>()
            && (1..=candidates.len()).contains(&number)
        {
            return Ok(Some(number - 1));
        }
        writeln!(output, "Choose one of the numbers above.")?;
    }
}

fn preview(value: &str) -> String {
    let line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = line.chars().filter(|character| {
        !character.is_control()
            && !matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    });
    let mut preview: String = characters.by_ref().take(100).collect();
    if characters.next().is_some() {
        preview.push('…');
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_uses_goals_and_accepts_a_number_without_an_id() {
        let candidates = ["Summarize notes", "Draft release notes"].map(|goal| RunCandidate {
            run_id: "internal-id".into(),
            goal: goal.into(),
            started_at: "2026-11-20T10:00:00Z".into(),
        });
        let mut output = Vec::new();
        assert_eq!(
            prompt(&candidates, &mut &b"3\n2\n"[..], &mut output).unwrap(),
            Some(1)
        );
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("2. Draft release notes"));
        assert!(!output.contains("internal-id"));
        assert_eq!(
            prompt(&candidates, &mut &b"\n"[..], &mut Vec::new()).unwrap(),
            None
        );
    }

    #[test]
    fn preview_bounds_lines_and_removes_terminal_controls() {
        assert_eq!(
            preview("Inspect\nproject\u{202e}\u{001b}"),
            "Inspect project"
        );
        assert_eq!(preview(&"x".repeat(101)), format!("{}…", "x".repeat(100)));
    }
}
