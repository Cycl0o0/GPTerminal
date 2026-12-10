//! The terminal while a full-screen interface has it: raw mode, the
//! alternate screen, bracketed paste and, when the `mouse` setting allows
//! it, the mouse.
//!
//! Whatever ends the interface gives the terminal back: leaving, an error,
//! a panic, and a process that is ended without waiting for the interface
//! ([`restore`]). The shell that started the program must never be left in
//! raw mode on the alternate screen.

use std::io::{self, BufWriter, Write};
use std::panic;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::{Frame, Terminal};

/// The stream an interface draws on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Stream {
    /// The conversation UI.
    Stdout = 1,
    /// The dashboard: the stream the command layer checked is a terminal.
    /// `gpterminal stats --tui > file` leaves the file empty instead of
    /// filling it with escape sequences, as 3.x did.
    Stderr = 2,
}

impl Stream {
    fn writer(self) -> Box<dyn Write + Send> {
        match self {
            Stream::Stdout => Box::new(io::stdout()),
            Stream::Stderr => Box::new(io::stderr()),
        }
    }
}

const FREE: u8 = 0;

/// The stream whose terminal is in an interface's modes and has to be put
/// back, or [`FREE`].
static TAKEN: AtomicU8 = AtomicU8::new(FREE);
static MOUSE_CAPTURED: AtomicBool = AtomicBool::new(false);
static PANIC_HOOK: Once = Once::new();

pub(crate) struct Screen {
    /// The stream writes every piece as it comes; a frame is sent in one go.
    terminal: Terminal<CrosstermBackend<BufWriter<Box<dyn Write + Send>>>>,
}

impl Screen {
    /// Takes the terminal on `stream`. With `mouse` the wheel scrolls, at
    /// the price of the terminal's own text selection.
    pub(crate) fn enter(stream: Stream, mouse: bool) -> io::Result<Screen> {
        PANIC_HOOK.call_once(|| {
            let previous = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                // The message would vanish with the alternate screen and
                // stair-step down the screen in raw mode.
                restore();
                previous(info);
            }));
        });
        enable_raw_mode()?;
        TAKEN.store(stream as u8, Ordering::SeqCst);
        let entered = (|| {
            let mut out = stream.writer();
            // A paste arrives as one event, rather than as keys, one of
            // which might be `q`.
            execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
            if mouse {
                execute!(out, EnableMouseCapture)?;
                MOUSE_CAPTURED.store(true, Ordering::SeqCst);
            }
            Terminal::new(CrosstermBackend::new(BufWriter::new(out)))
        })();
        match entered {
            Ok(terminal) => Ok(Screen { terminal }),
            Err(error) => {
                restore();
                Err(error)
            }
        }
    }

    /// Draws a frame, unless the terminal was given back meanwhile: a frame
    /// written after a panic's message would cover it.
    pub(crate) fn draw(&mut self, render: impl FnOnce(&mut Frame<'_>)) -> io::Result<()> {
        if !is_taken() {
            return Ok(());
        }
        self.terminal.draw(render).map(|_| ())
    }

    /// The next event, or `None` when `wait` passed without one.
    pub(crate) fn next_event(&self, wait: Duration) -> io::Result<Option<Event>> {
        if event::poll(wait)? {
            event::read().map(Some)
        } else {
            Ok(None)
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        restore();
    }
}

/// Whether an interface has the terminal. It loses it without being asked
/// when something panics.
pub(crate) fn is_taken() -> bool {
    TAKEN.load(Ordering::SeqCst) != FREE
}

/// Gives the terminal back. Does nothing when no interface has it, so every
/// way out may call it, the process's own exit on a signal included.
pub fn restore() {
    let stream = match TAKEN.swap(FREE, Ordering::SeqCst) {
        FREE => return,
        taken if taken == Stream::Stderr as u8 => Stream::Stderr,
        _ => Stream::Stdout,
    };
    let mut out = stream.writer();
    if MOUSE_CAPTURED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, DisableMouseCapture);
    }
    let _ = execute!(out, DisableBracketedPaste, LeaveAlternateScreen, Show);
    let _ = disable_raw_mode();
}
