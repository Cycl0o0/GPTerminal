//! The usage dashboard behind `gpterminal stats --tui`.
//!
//! This month's totals stay at the top whatever the size of the terminal;
//! the days, the commands, the models and the earlier months scroll below
//! them with the arrow keys, the page keys and the mouse wheel. 3.x drew one
//! static page that a 24-row terminal cut off above the totals.

mod summary;
mod view;
mod viewport;

use std::time::Duration;

use gpterminal_core::usage::UsageData;
use gpterminal_core::{Failure, Settings};
use gpterminal_ui::Term;
use tokio_util::sync::CancellationToken;

use crate::screen::{Screen, Stream};

use summary::Summary;
use view::Paint;
use viewport::{Flow, Viewport};

/// How long to wait for a key before looking at `stop` again.
const TICK: Duration = Duration::from_millis(200);

/// Shows the dashboard until the user leaves it or `stop` is cancelled (the
/// process was told to stop, or its terminal went away). It blocks its
/// thread; the terminal is restored before this returns, also on failure.
///
/// The settings give the budget (`cost_limit`, `warn_threshold`) and whether
/// the mouse wheel scrolls (`mouse`).
pub fn run(
    usage: &UsageData,
    settings: &Settings,
    term: &Term,
    stop: &CancellationToken,
) -> Result<(), Failure> {
    if !term.is_interactive() {
        return Err(Failure::usage("the dashboard needs a terminal")
            .with_hint("`gpterminal stats` prints the same figures"));
    }
    let summary = Summary::of(usage, settings.cost_limit(), settings.warn_threshold());
    let stderr = term.err();
    let paint = Paint {
        theme: stderr.theme(),
        unicode: stderr.caps().unicode,
    };
    let lost = |error| Failure::new("lost the terminal").with_source(error);

    let mut screen = Screen::enter(Stream::Stderr, settings.mouse())
        .map_err(|error| Failure::new("cannot open the dashboard").with_source(error))?;
    let mut viewport = Viewport::default();
    let mut stale = true;
    while !stop.is_cancelled() {
        if stale {
            screen
                .draw(|frame| view::draw(frame, &summary, &paint, &mut viewport))
                .map_err(lost)?;
            stale = false;
        }
        let event = match screen.next_event(TICK) {
            Ok(Some(event)) => event,
            Ok(None) => continue,
            // A terminal that went away is what `stop` reports next.
            Err(_) if stop.is_cancelled() => break,
            Err(error) => return Err(lost(error)),
        };
        match viewport.react(&event) {
            Flow::Leave => break,
            Flow::Redraw => stale = true,
            Flow::Stay => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use gpterminal_core::settings::Overrides;
    use gpterminal_core::{MapEnv, Paths};
    use gpterminal_ui::Capture;

    use super::*;

    #[test]
    fn without_a_terminal_the_dashboard_is_refused_with_the_plain_summary_as_hint() {
        let home = tempfile::tempdir().expect("tempdir");
        let settings = Settings::load(
            &Paths::at(home.path()),
            &MapEnv::new(),
            &Overrides::default(),
        )
        .expect("default settings");
        let capture = Capture::plain();
        let failure = run(
            &UsageData::default(),
            &settings,
            capture.term(),
            &CancellationToken::new(),
        )
        .expect_err("nothing to draw on");
        assert_eq!(failure.message(), "the dashboard needs a terminal");
        assert_eq!(failure.exit_code(), 2);
        assert_eq!(
            failure.hint(),
            Some("`gpterminal stats` prints the same figures")
        );
        assert_eq!(capture.out(), "");
        assert_eq!(capture.err(), "");
    }
}
