//! The live progress line a terminal shows while a run works.
//!
//! The engine reports a phase when it starts one. On a terminal the current
//! phase is one line that is redrawn in place with a spinner and the seconds
//! it has taken, and it becomes a finished line when the next phase starts.
//! Redrawing uses a carriage return and padding only, so it needs no cursor
//! control beyond what every terminal that is not `dumb` has.

use std::{
    io::{self, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::render::{Role, Style, terminal_text};

const ASCII_FRAMES: [&str; 4] = ["-", "\\", "|", "/"];
const BRAILLE_FRAMES: [&str; 10] = [
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];
/// The longest phase a live frame shows. A frame that wrapped could not be
/// redrawn in place, and the terminal's width is not known.
const LIVE_PHASE: usize = 60;
const REDRAW: Duration = Duration::from_millis(100);

/// Filters a message and keeps it on one line.
fn single_line(message: &str) -> String {
    terminal_text(message)
        .chars()
        .map(|character| match character {
            '\n' | '\t' => ' ',
            other => other,
        })
        .collect()
}

fn seconds(style: Style, elapsed: u64) -> String {
    format!("   {}", style.paint(Role::Dim, &format!("{elapsed}s")))
}

/// The live line: a spinner, the phase and the seconds it has taken.
pub(crate) fn frame(style: Style, phase: &str, elapsed: u64, tick: usize) -> String {
    let spinner = if style.unicode {
        BRAILLE_FRAMES[tick % BRAILLE_FRAMES.len()]
    } else {
        ASCII_FRAMES[tick % ASCII_FRAMES.len()]
    };
    let mut phase = single_line(phase);
    if phase.chars().count() > LIVE_PHASE {
        let ellipsis = if style.unicode { "\u{2026}" } else { "..." };
        let kept = LIVE_PHASE - ellipsis.chars().count();
        phase = phase.chars().take(kept).collect::<String>() + ellipsis;
    }
    format!(
        "{} {phase}{}",
        style.paint(Role::Accent, spinner),
        seconds(style, elapsed)
    )
}

/// A phase that completed. The seconds are left out when it took none.
pub(crate) fn finished(style: Style, phase: &str, elapsed: u64) -> String {
    let mut line = format!("{} {}", style.ok(), single_line(phase));
    if elapsed > 0 {
        line.push_str(&seconds(style, elapsed));
    }
    line
}

/// A phase that was live when the work stopped. It gets no mark: the error
/// that follows says what happened.
pub(crate) fn stopped(style: Style, phase: &str, elapsed: u64) -> String {
    let gutter = if style.unicode { " " } else { "  " };
    let mut line = format!("{gutter} {}", style.paint(Role::Dim, &single_line(phase)));
    if elapsed > 0 {
        line.push_str(&seconds(style, elapsed));
    }
    line
}

/// Whether a message states a fact about the run instead of starting a phase.
pub(crate) fn is_note(message: &str) -> bool {
    ["Run ", "Task   ", "Route  "]
        .iter()
        .any(|prefix| message.starts_with(prefix))
}

/// A note in the session's style. The engine writes notes in ASCII.
pub(crate) fn note(style: Style, message: &str) -> String {
    let message = single_line(message);
    let (label, rest) = message.split_once(' ').unwrap_or((message.as_str(), ""));
    let rest = format!(" {rest}")
        .replace(" -> ", &format!(" {} ", style.arrow()))
        .replace(" - ", &format!(" {} ", style.dot()));
    format!("{}{rest}", style.paint(Role::Dim, label))
}

/// How many columns a line takes, leaving out its colour sequences.
fn width(line: &str) -> usize {
    let mut columns = 0;
    let mut in_sequence = false;
    for character in line.chars() {
        if in_sequence {
            in_sequence = character != 'm';
        } else if character == '\u{1b}' {
            in_sequence = true;
        } else {
            columns += 1;
        }
    }
    columns
}

struct Phase {
    text: String,
    started: Instant,
}

/// How the live phase ended.
enum Ended {
    /// No phase was live.
    Idle,
    /// The phase left a line, and the cursor is on the line below it.
    Kept(String),
    /// The phase left nothing. Its frame is still on screen.
    Dropped,
}

/// What to write to the terminal for each thing that happens in a run.
pub(crate) struct Tracker {
    style: Style,
    /// Keep a line for every phase. Otherwise a phase that completed within
    /// the second leaves none: a run goes through several bookkeeping steps
    /// that take no time, and a line for each buries the ones that did.
    keep_all: bool,
    phase: Option<Phase>,
    tick: usize,
    /// The width of the live frame on screen.
    drawn: usize,
}

impl Tracker {
    pub(crate) fn new(style: Style, keep_all: bool) -> Self {
        Self {
            style,
            keep_all,
            phase: None,
            tick: 0,
            drawn: 0,
        }
    }

    fn is_live(&self) -> bool {
        self.phase.is_some()
    }

    /// Returns to the start of the live line and writes over all of it.
    fn over(&mut self, line: &str) -> String {
        let padding = self.drawn.saturating_sub(width(line));
        self.drawn = width(line);
        format!("\r{line}{}", " ".repeat(padding))
    }

    /// Clears the frame and returns to the start of its line.
    fn wipe(&mut self) -> String {
        let blank = " ".repeat(self.drawn);
        self.drawn = 0;
        format!("\r{blank}\r")
    }

    fn end(&mut self, completed: bool, now: Instant) -> Ended {
        let Some(phase) = self.phase.take() else {
            return Ended::Idle;
        };
        let elapsed = now.duration_since(phase.started).as_secs();
        if completed && elapsed == 0 && !self.keep_all {
            return Ended::Dropped;
        }
        let line = if completed {
            finished(self.style, &phase.text, elapsed)
        } else {
            stopped(self.style, &phase.text, elapsed)
        };
        let mut text = self.over(&line);
        self.drawn = 0;
        text.push('\n');
        Ended::Kept(text)
    }

    /// A message from the engine: a note, or the start of the next phase.
    pub(crate) fn report(&mut self, message: &str, now: Instant) -> String {
        let ended = self.end(true, now);
        if is_note(message) {
            let before = match ended {
                Ended::Idle => String::new(),
                Ended::Kept(text) => text,
                Ended::Dropped => self.wipe(),
            };
            return format!("{before}{}\n", note(self.style, message));
        }
        self.tick = 0;
        let first = frame(self.style, message, 0, self.tick);
        let text = match ended {
            Ended::Idle => first.clone(),
            Ended::Kept(text) => text + &first,
            Ended::Dropped => self.over(&first),
        };
        self.drawn = width(&first);
        self.phase = Some(Phase {
            text: message.to_owned(),
            started: now,
        });
        text
    }

    /// The next frame of the live phase, if there is one.
    pub(crate) fn tick(&mut self, now: Instant) -> Option<String> {
        let phase = self.phase.as_ref()?;
        self.tick += 1;
        let next = frame(
            self.style,
            &phase.text,
            now.duration_since(phase.started).as_secs(),
            self.tick,
        );
        Some(self.over(&next))
    }

    /// Ends the live phase, as completed or as stopped.
    pub(crate) fn finish(&mut self, completed: bool, now: Instant) -> String {
        match self.end(completed, now) {
            Ended::Idle => String::new(),
            Ended::Kept(text) => text,
            Ended::Dropped => self.wipe(),
        }
    }
}

/// How progress reaches the error stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Liveness {
    /// Not a terminal, or `--quiet`: nothing is written.
    Off,
    /// A terminal that cannot redraw a line: one line for each message.
    Lines,
    /// The live line.
    Live,
}

pub fn liveness(quiet: bool, is_terminal: bool, term: Option<&str>) -> Liveness {
    if quiet || !is_terminal {
        Liveness::Off
    } else if term == Some("dumb") {
        Liveness::Lines
    } else {
        Liveness::Live
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

struct State {
    tracker: Tracker,
    closed: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish(&self, completed: bool) {
        let text = self.lock().tracker.finish(completed, Instant::now());
        write(&text);
    }
}

fn write(text: &str) {
    if !text.is_empty() {
        let mut stream = io::stderr().lock();
        let _ = stream.write_all(text.as_bytes());
        let _ = stream.flush();
    }
}

/// The live line of this process, for `settle`.
static CURRENT: Mutex<Option<Weak<Shared>>> = Mutex::new(None);

/// Ends the live phase before something else writes to the terminal, such as
/// a question that waits for an answer. Without this the next redraw would
/// write over it.
pub fn settle() {
    let current = CURRENT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(Weak::upgrade);
    if let Some(shared) = current {
        shared.finish(true);
    }
}

/// Progress for one process: off, a line for each message, or the live line.
pub struct ProgressLine {
    liveness: Liveness,
    shared: Option<Arc<Shared>>,
    redraw: Option<JoinHandle<()>>,
}

impl ProgressLine {
    /// `keep_all` keeps a line for every phase, for `--verbose`.
    pub fn new(liveness: Liveness, style: Style, keep_all: bool) -> Self {
        if liveness != Liveness::Live {
            return Self {
                liveness,
                shared: None,
                redraw: None,
            };
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                tracker: Tracker::new(style, keep_all),
                closed: false,
            }),
            wake: Condvar::new(),
        });
        *CURRENT.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::downgrade(&shared));
        let redraw = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("progress".to_owned())
                .spawn(move || redraw(&shared))
                .ok()
        };
        Self {
            liveness,
            shared: Some(shared),
            redraw,
        }
    }

    /// Whether progress, and with it the task and route of a run, is shown.
    pub fn is_shown(&self) -> bool {
        self.liveness != Liveness::Off
    }

    /// A message from the engine.
    pub fn report(&self, message: &str) {
        match (&self.shared, self.liveness) {
            (Some(shared), _) => {
                let text = shared.lock().tracker.report(message, Instant::now());
                write(&text);
                shared.wake.notify_all();
            }
            (None, Liveness::Lines) => write(&format!("{}\n", terminal_text(message))),
            (None, _) => {}
        }
    }

    /// Ends the live phase when a command returns.
    pub fn finish(&self, completed: bool) {
        if let Some(shared) = &self.shared {
            shared.finish(completed);
        }
    }
}

impl Drop for ProgressLine {
    fn drop(&mut self) {
        let Some(shared) = &self.shared else {
            return;
        };
        shared.finish(false);
        shared.lock().closed = true;
        shared.wake.notify_all();
        if let Some(redraw) = self.redraw.take() {
            let _ = redraw.join();
        }
    }
}

/// Redraws the live phase until the line closes. It sleeps while no phase
/// is live.
fn redraw(shared: &Shared) {
    let mut state = shared.lock();
    while !state.closed {
        state = if state.tracker.is_live() {
            shared
                .wake
                .wait_timeout(state, REDRAW)
                .map(|(state, _)| state)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0)
        } else {
            shared
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner)
        };
        if state.closed {
            break;
        }
        if let Some(text) = state.tracker.tick(Instant::now()) {
            write(&text);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const UNICODE: Style = Style {
        color: false,
        unicode: true,
    };
    const COLOR: Style = Style {
        color: true,
        unicode: true,
    };

    fn uncoloured(text: &str) -> String {
        let mut plain = String::new();
        let mut rest = text;
        while let Some(start) = rest.find("\u{1b}[") {
            plain.push_str(&rest[..start]);
            let end = rest[start..].find('m').unwrap();
            rest = &rest[start + end + 1..];
        }
        plain + rest
    }

    #[test]
    fn a_live_frame_shows_the_phase_and_the_seconds() {
        assert_eq!(
            frame(Style::PLAIN, "Generating structured report", 12, 0),
            "- Generating structured report   12s"
        );
        assert_eq!(frame(Style::PLAIN, "Drafting", 0, 1), "\\ Drafting   0s");
        assert_eq!(frame(Style::PLAIN, "Drafting", 0, 4), "- Drafting   0s");
        assert_eq!(frame(UNICODE, "Drafting", 3, 2), "\u{2839} Drafting   3s");
        assert_ne!(
            frame(UNICODE, "Drafting", 3, 2),
            frame(UNICODE, "Drafting", 3, 3)
        );
        assert_eq!(
            frame(UNICODE, "Drafting", 3, 12),
            frame(UNICODE, "Drafting", 3, 2)
        );
    }

    #[test]
    fn a_finished_phase_gets_a_mark_and_a_stopped_one_does_not() {
        assert_eq!(
            finished(Style::PLAIN, "Verifying report draft", 0),
            "ok Verifying report draft"
        );
        assert_eq!(
            finished(UNICODE, "Generating structured report", 14),
            "\u{2713} Generating structured report   14s"
        );
        assert_eq!(
            stopped(Style::PLAIN, "Generating structured report", 5),
            "   Generating structured report   5s"
        );
        assert_eq!(
            stopped(UNICODE, "Report committed", 0),
            "  Report committed"
        );
    }

    #[test]
    fn notes_are_recognised_and_drawn_in_the_session_s_style() {
        assert!(is_note("Run run-1"));
        assert!(is_note("Task   summary - complexity 1 - risk low"));
        assert!(is_note("Route  worker -> ollama/m - effort low"));
        assert!(!is_note("Generating structured report"));
        assert!(!is_note("Routed elsewhere"));
        let task = "Task   summary - complexity 1 - risk low";
        assert_eq!(note(Style::PLAIN, task), task);
        assert_eq!(
            note(UNICODE, task),
            "Task   summary \u{b7} complexity 1 \u{b7} risk low"
        );
        assert_eq!(
            note(UNICODE, "Route  worker -> ollama/m - effort low"),
            "Route  worker \u{2192} ollama/m \u{b7} effort low"
        );
        assert_eq!(note(UNICODE, "Run run-123"), "Run run-123");
    }

    #[test]
    fn colour_wraps_the_same_text_and_hostile_text_is_filtered() {
        for (coloured, plain) in [
            (
                frame(COLOR, "Drafting", 3, 2),
                frame(UNICODE, "Drafting", 3, 2),
            ),
            (
                finished(COLOR, "Drafting", 3),
                finished(UNICODE, "Drafting", 3),
            ),
            (
                stopped(COLOR, "Drafting", 3),
                stopped(UNICODE, "Drafting", 3),
            ),
            (note(COLOR, "Run run-123"), note(UNICODE, "Run run-123")),
        ] {
            assert!(coloured.contains("\u{1b}["), "{coloured:?}");
            assert_eq!(uncoloured(&coloured), plain);
        }
        let hostile = "ev\u{1b}[31mil\u{202e}";
        assert_eq!(frame(Style::PLAIN, hostile, 0, 0), "- ev[31mil   0s");
        assert_eq!(finished(Style::PLAIN, hostile, 0), "ok ev[31mil");
        assert_eq!(
            note(Style::PLAIN, &format!("Run {hostile}")),
            "Run ev[31mil"
        );
    }

    #[test]
    fn a_live_frame_stays_on_one_short_line() {
        assert_eq!(
            frame(Style::PLAIN, "two\nlines\there", 0, 0),
            "- two lines here   0s"
        );
        assert_eq!(
            frame(Style::PLAIN, &"a".repeat(100), 0, 0),
            format!("- {}...   0s", "a".repeat(57))
        );
        assert_eq!(
            frame(UNICODE, &"a".repeat(100), 0, 0),
            format!("\u{280b} {}\u{2026}   0s", "a".repeat(59))
        );
        assert_eq!(
            finished(Style::PLAIN, &"a".repeat(100), 0),
            format!("ok {}", "a".repeat(100))
        );
    }

    fn after(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn a_run_draws_notes_then_a_live_phase_that_becomes_a_finished_line() {
        let start = Instant::now();
        let mut tracker = Tracker::new(Style::PLAIN, true);
        assert_eq!(tracker.tick(start), None);
        assert_eq!(tracker.report("Run run-1", start), "Run run-1\n");
        assert_eq!(
            tracker.report("Generating structured report", start),
            "- Generating structured report   0s"
        );
        assert_eq!(
            tracker.tick(after(start, 2)).as_deref(),
            Some("\r\\ Generating structured report   2s")
        );
        assert_eq!(
            tracker.report("Verifying report draft", after(start, 3)),
            "\rok Generating structured report   3s\n- Verifying report draft   0s"
        );
        // The finished line is shorter than the frame it replaces, so it is
        // padded to cover the frame's last four characters.
        assert_eq!(
            tracker.finish(true, after(start, 3)),
            "\rok Verifying report draft    \n"
        );
        assert_eq!(tracker.tick(after(start, 4)), None);
        assert_eq!(tracker.finish(true, after(start, 4)), "");
    }

    #[test]
    fn a_phase_that_stops_gets_no_mark_and_a_note_ends_the_live_phase() {
        let start = Instant::now();
        let mut tracker = Tracker::new(Style::PLAIN, false);
        tracker.report("Generating structured report", start);
        assert_eq!(
            tracker.finish(false, after(start, 5)),
            "\r   Generating structured report   5s\n"
        );

        tracker.report("Generating structured report", start);
        assert_eq!(
            tracker.report("Run run-2", after(start, 1)),
            "\rok Generating structured report   1s\nRun run-2\n"
        );
        assert_eq!(tracker.finish(true, after(start, 1)), "");
    }

    #[test]
    fn a_phase_that_took_no_time_leaves_no_line_unless_every_phase_is_kept() {
        let start = Instant::now();
        let mut tracker = Tracker::new(Style::PLAIN, false);
        assert_eq!(
            tracker.report("Checking configured model", start),
            "- Checking configured model   0s"
        );
        // The next phase is drawn over the one that took no time.
        assert_eq!(
            tracker.report("Generating structured report", start),
            "\r- Generating structured report   0s"
        );
        assert_eq!(
            tracker.report("Verifying report draft", after(start, 14)),
            "\rok Generating structured report   14s\n- Verifying report draft   0s"
        );
        // A shorter frame is padded over the longer one it replaces.
        assert_eq!(
            tracker.report("Saved", after(start, 14)),
            format!("\r- Saved   0s{}", " ".repeat(17))
        );
        // A note starts on a line of its own, so the frame is wiped first.
        assert_eq!(
            tracker.report("Run run-2", after(start, 14)),
            format!("\r{}\rRun run-2\n", " ".repeat(12))
        );
        tracker.report("Report committed", after(start, 14));
        assert_eq!(
            tracker.finish(true, after(start, 14)),
            format!("\r{}\r", " ".repeat(23))
        );
        assert_eq!(tracker.finish(true, after(start, 14)), "");

        // A phase that stopped is always kept: it says where the work was.
        tracker.report("Report committed", start);
        assert_eq!(
            tracker.finish(false, start),
            format!("\r   Report committed{}\n", " ".repeat(4))
        );
    }

    #[test]
    fn progress_is_live_only_on_a_terminal_that_can_redraw_a_line() {
        assert_eq!(
            liveness(false, true, Some("xterm-256color")),
            Liveness::Live
        );
        assert_eq!(liveness(false, true, None), Liveness::Live);
        assert_eq!(liveness(false, true, Some("dumb")), Liveness::Lines);
        assert_eq!(
            liveness(false, false, Some("xterm-256color")),
            Liveness::Off
        );
        assert_eq!(liveness(true, true, Some("xterm-256color")), Liveness::Off);
    }

    #[test]
    fn a_line_that_is_off_shows_nothing_and_says_so() {
        let line = ProgressLine::new(Liveness::Off, Style::PLAIN, false);
        assert!(!line.is_shown());
        line.report("Generating structured report");
        line.finish(true);
    }
}
