//! `⠋ asking claude-sonnet-5-5… 3s`: shown on stderr while something that
//! can take a moment is under way, and gone without a trace when it ends.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::Look;
use crate::layout;
use crate::style::{Glyphs, Role};
use crate::term::{PinId, Printer, Term};

/// Work that finishes sooner than this shows no spinner: a flash of one is
/// noise.
const DELAY: Duration = Duration::from_millis(150);
/// From here on the line also says how long it has been.
const SHOW_ELAPSED_AFTER: Duration = Duration::from_secs(2);

struct State {
    label: String,
    stopped: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

/// A running spinner. It stops and erases itself when dropped.
///
/// Lines printed through the [`Term`] while it runs appear above it. On a
/// stderr that is not a terminal it shows nothing at all.
pub struct Spinner {
    shared: Arc<Shared>,
    ticker: Option<JoinHandle<()>>,
}

impl Spinner {
    /// The line a spinner shows after `elapsed`, for a front end that draws
    /// it into a block it already has rather than on a pin of its own: the
    /// inline answer, whose unfinished text and wait share the terminal's
    /// one live block.
    pub fn frame(label: &str, elapsed: Duration, look: &Look) -> Line<'static> {
        frame(label, elapsed, look)
    }

    /// `label` says what is happening, in the present tense and without a
    /// trailing ellipsis: `asking claude-sonnet-5-5`.
    pub fn start(term: &Term, label: impl Into<String>) -> Spinner {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                label: label.into(),
                stopped: false,
            }),
            wake: Condvar::new(),
        });
        let ticker = term.err().caps().tty.then(|| {
            let term = term.clone();
            let shared = Arc::clone(&shared);
            thread::spawn(move || tick(&term, &shared))
        });
        Spinner { shared, ticker }
    }

    /// Changes what the spinner says while it keeps counting.
    pub fn set_label(&self, label: impl Into<String>) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .label = label.into();
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stopped = true;
        self.shared.wake.notify_all();
        if let Some(ticker) = self.ticker.take() {
            // The ticker erases the line on its way out; a ticker that
            // panicked has nothing left to clean up.
            let _ = ticker.join();
        }
    }
}

fn tick(term: &Term, shared: &Shared) {
    let printer = term.err();
    let Some(pin) = printer.pin() else {
        return;
    };
    let started = Instant::now();
    let mut wait = DELAY;
    loop {
        let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (state, _) = shared
            .wake
            .wait_timeout_while(state, wait, |state| !state.stopped)
            .unwrap_or_else(PoisonError::into_inner);
        if state.stopped {
            break;
        }
        let label = state.label.clone();
        drop(state);
        wait = Glyphs::SPINNER_INTERVAL;
        draw(&printer, pin, &label, started.elapsed());
    }
    printer.unpin(pin);
}

fn draw(printer: &Printer<'_>, pin: PinId, label: &str, elapsed: Duration) {
    // Fitted to the room a pinned line has, which is narrower than the
    // terminal: cut again by the printer, the line would lose its time.
    let line = frame(label, elapsed, &printer.pinned_look());
    printer.set_pin(pin, &line.into());
}

/// The spinner line after `elapsed`. A label too long for the width is cut,
/// not the time beside it.
fn frame(label: &str, elapsed: Duration, look: &Look) -> Line<'static> {
    let frames = look.glyphs.spinner;
    let step = elapsed.as_millis() / Glyphs::SPINNER_INTERVAL.as_millis().max(1);
    let glyph = frames[usize::try_from(step).unwrap_or(0) % frames.len()];
    let time =
        (elapsed >= SHOW_ELAPSED_AFTER).then(|| format!(" {}", crate::units::clock(elapsed)));
    let fixed = glyph.width() + 1 + time.as_deref().map_or(0, str::width);
    let label = layout::truncate(
        &Span::raw(format!("{label}{}", look.glyphs.ellipsis)).into(),
        look.width().saturating_sub(fixed),
        look.glyphs.ellipsis,
    );
    let mut line = Line::from(vec![
        Span::styled(glyph, look.style(Role::Accent)),
        Span::raw(" "),
    ]);
    line.spans.extend(label.spans);
    if let Some(time) = time {
        line.spans.push(Span::styled(time, look.style(Role::Dim)));
    }
    line
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::ThemeMode;
    use ratatui::style::{Color, Modifier, Style};

    use super::*;
    use crate::style::{ColorLevel, Theme};
    use crate::term::Capture;
    use crate::term::tests::{pipe, rendered, terminal};

    fn look(glyphs: &'static Glyphs, width: usize) -> Look {
        Look::sized(
            Theme::new(ThemeMode::Auto, ColorLevel::Ansi16),
            glyphs,
            width,
        )
    }

    fn text(label: &str, millis: u64, look: &Look) -> String {
        frame(label, Duration::from_millis(millis), look)
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn the_line_says_what_is_happening_and_after_two_seconds_for_how_long() {
        let wide = look(&Glyphs::UNICODE, 80);
        let asking = "asking claude-sonnet-5-5";
        assert_eq!(text(asking, 0, &wide), "⠋ asking claude-sonnet-5-5…");
        assert_eq!(text(asking, 1999, &wide), "⠼ asking claude-sonnet-5-5…");
        assert_eq!(text(asking, 3400, &wide), "⠹ asking claude-sonnet-5-5… 3s");
        assert_eq!(text("running tests", 59_999, &wide), "⠏ running tests… 59s");
        assert_eq!(
            text("running tests", 75_000, &wide),
            "⠧ running tests… 1m 15s"
        );
        assert_eq!(
            text("running tests", 3_725_000, &wide),
            "⠹ running tests… 1h 02m"
        );
    }

    #[test]
    fn the_glyph_advances_every_80_milliseconds_and_comes_round_again() {
        let wide = look(&Glyphs::UNICODE, 80);
        let glyph = |millis| text("x", millis, &wide).chars().next();
        assert_eq!(glyph(0), Some('⠋'));
        assert_eq!(glyph(79), Some('⠋'));
        assert_eq!(glyph(80), Some('⠙'));
        assert_eq!(glyph(720), Some('⠏'));
        assert_eq!(glyph(800), Some('⠋'));
        let ascii = look(&Glyphs::ASCII, 80);
        assert_eq!(text("reading config", 80, &ascii), "\\ reading config...");
        assert_eq!(
            text("reading config", 2000 + 240, &ascii),
            "- reading config... 2s"
        );
    }

    #[test]
    fn a_long_label_is_cut_and_the_time_kept() {
        let narrow = look(&Glyphs::UNICODE, 24);
        let label = "downloading the release archive";
        let line = text(label, 12_000, &narrow);
        assert_eq!(line, "⠋ downloading the r… 12s");
        assert_eq!(line.width(), 24);
        assert_eq!(text(label, 0, &narrow), "⠋ downloading the relea…");
    }

    #[test]
    fn a_pinned_spinner_keeps_its_time_when_the_label_is_cut() {
        let label = "asking claude-sonnet-5-5, attempt 2 of 3";
        let drawn = |columns: u16, millis: u64| {
            let capture = Capture::new(pipe(), terminal(columns));
            let err = capture.term().err();
            let pin = err.pin().expect("stderr is a terminal");
            draw(&err, pin, label, Duration::from_millis(millis));
            rendered(&capture.err()).remove(0)
        };
        // A pinned line has three columns less than the terminal: one at
        // the edge and two for the `^C` that Ctrl-C echoes.
        let cut = drawn(41, 2400);
        assert_eq!(cut, "⠋ asking claude-sonnet-5-5, attemp… 2s");
        assert!(cut.width() <= 38);
        // The widest terminal that still cuts, and the first that does not.
        assert_eq!(
            drawn(48, 2400),
            "⠋ asking claude-sonnet-5-5, attempt 2 of… 2s"
        );
        assert_eq!(drawn(49, 2400), format!("⠋ {label}… 2s"));
        assert_eq!(drawn(32, 0), "⠋ asking claude-sonnet-5-5,…");
    }

    #[test]
    fn a_line_break_in_the_label_is_shown_not_dropped() {
        let wide = look(&Glyphs::UNICODE, 80);
        assert_eq!(text("running\nnpm test", 0, &wide), "⠋ running\\nnpm test…");
    }

    #[test]
    fn only_the_glyph_is_accented_and_the_time_is_dim() {
        let line = frame(
            "asking",
            Duration::from_secs(5),
            &look(&Glyphs::UNICODE, 80),
        );
        assert_eq!(line.spans[0].style, Style::new().fg(Color::Cyan));
        assert_eq!(line.spans[2].style, Style::new());
        let time = line.spans.last().expect("the elapsed time");
        assert_eq!(time.content, " 5s");
        assert_eq!(time.style, Style::new().add_modifier(Modifier::DIM));
    }
}
