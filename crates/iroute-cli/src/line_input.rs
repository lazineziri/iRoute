//! Reads the lines typed at the session prompt, with editing and history.
//!
//! The history lasts for the session and is kept in memory only.

use std::borrow::Cow;

use rustyline::{
    Editor, Helper, completion::Completer, error::ReadlineError, highlight::Highlighter,
    hint::Hinter, history::DefaultHistory, validate::Validator,
};

use crate::{
    Failure,
    render::{self, Style},
};

/// What was typed at the prompt.
pub(crate) enum Typed {
    Line(String),
    /// The input ended, or the session was interrupted at the prompt.
    Closed,
}

/// The prompt in two forms. The editor measures the plain one to place the
/// cursor and draws the coloured one.
struct Prompt {
    plain: String,
    drawn: String,
}

impl Prompt {
    fn new(style: Style) -> Self {
        Self {
            plain: render::prompt(Style {
                color: false,
                ..style
            }),
            drawn: render::prompt(style),
        }
    }
}

impl Highlighter for Prompt {
    fn highlight_prompt<'b, 's: 'b, 'p: 'b>(
        &'s self,
        _prompt: &'p str,
        _default: bool,
    ) -> Cow<'b, str> {
        Cow::Borrowed(&self.drawn)
    }
}

impl Completer for Prompt {
    type Candidate = String;
}

impl Hinter for Prompt {
    type Hint = String;
}

impl Validator for Prompt {}

impl Helper for Prompt {}

fn failure() -> Failure {
    Failure::new(8, "io_error", "Could not read or write the terminal.")
}

fn typed(result: rustyline::Result<String>) -> Result<Typed, Failure> {
    match result {
        Ok(line) => Ok(Typed::Line(line)),
        Err(ReadlineError::Eof | ReadlineError::Interrupted) => Ok(Typed::Closed),
        Err(_) => Err(failure()),
    }
}

/// The session's input line.
pub(crate) struct LineInput {
    editor: Editor<Prompt, DefaultHistory>,
    plain: String,
}

impl LineInput {
    pub(crate) fn new(style: Style) -> Result<Self, Failure> {
        let prompt = Prompt::new(style);
        let plain = prompt.plain.clone();
        let mut editor = Editor::new().map_err(|_| failure())?;
        editor.set_helper(Some(prompt));
        Ok(Self { editor, plain })
    }

    /// Shows the prompt and reads one line. A line that is not blank joins
    /// the history.
    pub(crate) fn read(&mut self) -> Result<Typed, Failure> {
        let line = typed(self.editor.readline(&self.plain))?;
        if let Typed::Line(text) = &line
            && !text.trim().is_empty()
        {
            let _ = self.editor.add_history_entry(text.trim());
        }
        Ok(line)
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use rustyline::{error::ReadlineError, highlight::Highlighter};

    use super::*;

    #[test]
    fn a_line_is_passed_on_and_the_end_of_input_closes_the_session() {
        assert!(matches!(
            typed(Ok("  /help ".to_owned())),
            Ok(Typed::Line(line)) if line == "  /help "
        ));
        assert!(matches!(typed(Err(ReadlineError::Eof)), Ok(Typed::Closed)));
        assert!(matches!(
            typed(Err(ReadlineError::Interrupted)),
            Ok(Typed::Closed)
        ));
        let failure = typed(Err(ReadlineError::Io(io::Error::other("gone"))))
            .err()
            .unwrap();
        assert_eq!(failure.code, "io_error");
    }

    #[test]
    fn the_editor_is_given_a_plain_prompt_and_draws_the_coloured_one() {
        let colour = Style {
            color: true,
            unicode: true,
        };
        let prompt = Prompt::new(colour);
        assert_eq!(prompt.plain, "\u{203a} ");
        assert!(prompt.drawn.contains('\u{1b}'));
        assert_eq!(prompt.highlight_prompt(&prompt.plain, true), prompt.drawn);

        let plain = Prompt::new(Style::PLAIN);
        assert_eq!(plain.plain, "> ");
        assert_eq!(plain.drawn, "> ");
    }
}
