use std::io::{self, BufRead, IsTerminal, Write};

use crate::Failure;

pub fn require_terminal(non_interactive: bool, message: &'static str) -> Result<(), Failure> {
    if non_interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(Failure::new(4, "approval_required", message));
    }
    Ok(())
}

pub fn confirm(preview: &str, instruction: &str, token: &str) -> Result<bool, Failure> {
    // A live progress line would be redrawn over the question.
    crate::progress::settle();
    prompt(
        preview,
        instruction,
        token,
        &mut io::stdin().lock(),
        &mut io::stderr().lock(),
    )
    .map_err(|_| Failure::new(8, "io_error", "Could not read the approval."))
}

pub fn prompt(
    preview: &str,
    instruction: &str,
    token: &str,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> io::Result<bool> {
    write!(output, "{preview}\n{instruction}")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(answer.trim() == token)
}
