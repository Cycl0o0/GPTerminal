//! Everything written to the two streams goes through one [`Screen`], so
//! output from different threads never interleaves and the lines pinned at
//! the bottom of the terminal (a spinner, a block still being streamed, a
//! prompt) stay intact around whatever is printed above them.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::panic;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(test, feature = "test-util"))]
use std::sync::{Arc, Mutex, PoisonError};

use crossterm::terminal;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Out,
    Err,
}

#[cfg(any(test, feature = "test-util"))]
pub(crate) type Buffer = Arc<Mutex<Vec<u8>>>;

pub(crate) enum Sink {
    Stdout,
    Stderr,
    #[cfg(any(test, feature = "test-util"))]
    Buffer(Buffer),
}

impl Sink {
    fn write(&self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Sink::Stdout => {
                let mut stdout = io::stdout().lock();
                stdout.write_all(bytes)?;
                stdout.flush()
            }
            Sink::Stderr => {
                let mut stderr = io::stderr().lock();
                stderr.write_all(bytes)?;
                stderr.flush()
            }
            #[cfg(any(test, feature = "test-util"))]
            Sink::Buffer(buffer) => {
                buffer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(bytes);
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PinId(u64);

/// Lines kept at the bottom of the terminal and redrawn in place.
struct Pin {
    id: PinId,
    stream: Stream,
    lines: Vec<String>,
    /// Row and column, within the lines, where the cursor waits; the end of
    /// the last line when `None`.
    caret: Option<(usize, usize)>,
    /// A question waiting for its answer. It is shown in preference to every
    /// other pin: a spinner started meanwhile must not cover it.
    prompt: bool,
}

/// The frame on the terminal right now.
struct Drawn {
    stream: Stream,
    rows: usize,
    /// How many rows below the frame's first row the cursor was left.
    cursor_row: usize,
}

pub(crate) struct Screen {
    out: Sink,
    err: Sink,
    out_terminal: bool,
    err_terminal: bool,
    /// Oldest first. One of them is on the terminal: see `shown_pin`.
    pins: Vec<Pin>,
    next_pin: u64,
    drawn: Option<Drawn>,
    /// The last write to the terminal did not end its line, so a frame
    /// cannot be drawn without splitting that line.
    mid_line: bool,
    /// A prompt holds the terminal in raw mode, where a line feed no longer
    /// returns the carriage.
    raw: bool,
    /// Per stream: the last fragment ended in a carriage return, which is
    /// held back until the next one shows whether a line feed follows it.
    held_return: [bool; 2],
}

/// `bytes` with a carriage return before every line feed that lacks one.
fn with_carriage_returns(bytes: &[u8]) -> Vec<u8> {
    let mut translated = Vec::with_capacity(bytes.len() + 8);
    let mut previous = 0;
    for &byte in bytes {
        if byte == b'\n' && previous != b'\r' {
            translated.push(b'\r');
        }
        translated.push(byte);
        previous = byte;
    }
    translated
}

impl Screen {
    pub(crate) fn new(out: Sink, out_terminal: bool, err: Sink, err_terminal: bool) -> Screen {
        Screen {
            out,
            err,
            out_terminal,
            err_terminal,
            pins: Vec::new(),
            next_pin: 0,
            drawn: None,
            mid_line: false,
            raw: false,
            held_return: [false; 2],
        }
    }

    fn sink(&self, stream: Stream) -> &Sink {
        match stream {
            Stream::Out => &self.out,
            Stream::Err => &self.err,
        }
    }

    fn is_terminal(&self, stream: Stream) -> bool {
        match stream {
            Stream::Out => self.out_terminal,
            Stream::Err => self.err_terminal,
        }
    }

    /// Writes permanent output. Two streams that are both terminals are
    /// taken to be the same terminal, which is what a shell gives a command.
    pub(crate) fn write(&mut self, stream: Stream, bytes: &[u8]) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        *self.held_return(stream) = false;
        if !self.is_terminal(stream) {
            return self.sink(stream).write(bytes);
        }
        self.hide()?;
        if self.raw {
            self.sink(stream).write(&with_carriage_returns(bytes))?;
        } else {
            self.sink(stream).write(bytes)?;
        }
        self.mid_line = bytes.last() != Some(&b'\n');
        self.refresh()
    }

    /// Says whether the terminal is in raw mode, so that what is printed
    /// while a prompt is open still starts each line at the left edge.
    pub(crate) fn set_raw(&mut self, raw: bool) {
        self.raw = raw;
    }

    /// The carriage return held back from the last fragment on `stream`.
    pub(crate) fn held_return(&mut self, stream: Stream) -> &mut bool {
        &mut self.held_return[stream as usize]
    }

    /// Ends a line left unfinished, so that what follows starts at the left
    /// edge.
    fn finish_line(&mut self, stream: Stream) -> io::Result<()> {
        if self.mid_line {
            self.sink(stream).write(b"\r\n")?;
            self.mid_line = false;
        }
        Ok(())
    }

    /// `prompt` marks a question, which is shown in preference to any
    /// other pin.
    pub(crate) fn pin(&mut self, stream: Stream, prompt: bool) -> PinId {
        let id = PinId(self.next_pin);
        self.next_pin += 1;
        self.pins.push(Pin {
            id,
            stream,
            lines: Vec::new(),
            caret: None,
            prompt,
        });
        id
    }

    /// The pin on the terminal: the newest question, or else the newest pin.
    /// An older one comes back when that ends.
    fn shown_pin(&self) -> Option<usize> {
        self.pins
            .iter()
            .rposition(|pin| pin.prompt)
            .or(self.pins.len().checked_sub(1))
    }

    /// Replaces what a pin shows. The lines must already fit the terminal's
    /// width and height: a line that wrapped would throw off the cursor
    /// arithmetic that redraws the frame.
    pub(crate) fn set_pin(
        &mut self,
        id: PinId,
        lines: Vec<String>,
        caret: Option<(usize, usize)>,
    ) -> io::Result<()> {
        let Some(index) = self.pins.iter().position(|pin| pin.id == id) else {
            return Ok(());
        };
        self.pins[index].lines = lines;
        self.pins[index].caret = caret;
        // A spinner ticking behind a question has nothing to redraw.
        if self.shown_pin() == Some(index) {
            self.refresh()
        } else {
            Ok(())
        }
    }

    pub(crate) fn unpin(&mut self, id: PinId) -> io::Result<()> {
        self.pins.retain(|pin| pin.id != id);
        self.refresh()
    }

    /// Brings the terminal in line with the pin to show.
    fn refresh(&mut self) -> io::Result<()> {
        let Some(index) = self.shown_pin() else {
            return self.hide();
        };
        if self.pins[index].lines.is_empty() {
            return self.hide();
        }
        let stream = self.pins[index].stream;
        if self.mid_line {
            self.hide()?;
            if !self.pins[index].prompt {
                return Ok(());
            }
            // A question does not wait for the line above it to be finished:
            // nobody should be answering something they cannot see.
            self.finish_line(stream)?;
        }
        let lines = std::mem::take(&mut self.pins[index].lines);
        let drawn = self.draw(stream, &lines, self.pins[index].caret);
        self.pins[index].lines = lines;
        drawn
    }

    /// Draws a frame over the one already on the terminal, leaving the
    /// cursor at `caret` (row and column within the frame) or at the end of
    /// the last line.
    fn draw(
        &mut self,
        stream: Stream,
        lines: &[String],
        caret: Option<(usize, usize)>,
    ) -> io::Result<()> {
        if lines.is_empty() || self.drawn.as_ref().is_some_and(|d| d.stream != stream) {
            self.hide()?;
        }
        if lines.is_empty() {
            return Ok(());
        }
        // Writing into a String cannot fail.
        let mut frame = String::new();
        if let Some(drawn) = &self.drawn
            && drawn.cursor_row > 0
        {
            let _ = write!(frame, "\x1b[{}A", drawn.cursor_row);
        }
        frame.push('\r');
        for (row, line) in lines.iter().enumerate() {
            if row > 0 {
                // Raw mode turns off the terminal's own newline translation.
                frame.push_str("\r\n");
            }
            frame.push_str(line);
            frame.push_str("\x1b[K");
        }
        frame.push_str("\x1b[J");
        let last = lines.len() - 1;
        let cursor_row = match caret {
            Some((row, column)) => {
                let row = row.min(last);
                if row < last {
                    let _ = write!(frame, "\x1b[{}A", last - row);
                }
                frame.push('\r');
                if column > 0 {
                    let _ = write!(frame, "\x1b[{column}C");
                }
                row
            }
            None => last,
        };
        self.sink(stream).write(frame.as_bytes())?;
        self.drawn = Some(Drawn {
            stream,
            rows: lines.len(),
            cursor_row,
        });
        Ok(())
    }

    /// Erases the frame on the terminal, leaving the cursor where its first
    /// row began.
    fn hide(&mut self) -> io::Result<()> {
        let Some(drawn) = self.drawn.take() else {
            return Ok(());
        };
        let mut erase = String::new();
        if drawn.cursor_row > 0 {
            let _ = write!(erase, "\x1b[{}A", drawn.cursor_row);
        }
        // Row by row, not "erase to the end of the screen": a terminal
        // multiplexer takes that, sent from the top-left corner, as a screen
        // being cleared and saves the erased frame to its scrollback.
        erase.push_str("\r\x1b[2K");
        for _ in 1..drawn.rows {
            erase.push_str("\x1b[1B\x1b[2K");
        }
        if drawn.rows > 1 {
            let _ = write!(erase, "\x1b[{}A", drawn.rows - 1);
        }
        self.sink(drawn.stream).write(erase.as_bytes())
    }
}

/// Raw mode belongs to the terminal, which the whole process shares, so
/// whether this crate switched it on is process-wide state too.
static RAW_MODE: AtomicBool = AtomicBool::new(false);

const ENTER_PROMPT: &[u8] = b"\x1b[?2004h";
const HIDE_CURSOR: &[u8] = b"\x1b[?25l";
/// Bracketed paste off and the cursor shown: what leaving a prompt puts
/// back.
pub const LEAVE_PROMPT: &[u8] = b"\x1b[?2004l\x1b[?25h";

/// Raw mode for the lifetime of the value. Keys arrive one at a time and
/// unechoed, and a paste arrives as one event instead of as typing.
pub(crate) struct RawMode(());

impl RawMode {
    pub(crate) fn enter(hide_cursor: bool) -> io::Result<RawMode> {
        static PANIC_HOOK: Once = Once::new();
        // A panic message printed in raw mode would stair-step down the
        // screen, and the shell would be left without echo.
        PANIC_HOOK.call_once(|| {
            let previous = panic::take_hook();
            panic::set_hook(Box::new(move |info| {
                restore();
                previous(info);
            }));
        });
        terminal::enable_raw_mode()?;
        RAW_MODE.store(true, Ordering::SeqCst);
        let _ = Sink::Stderr.write(ENTER_PROMPT);
        if hide_cursor {
            let _ = Sink::Stderr.write(HIDE_CURSOR);
        }
        Ok(RawMode(()))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        restore();
    }
}

/// Puts the terminal back the way a prompt found it: cooked mode, cursor
/// shown. It does nothing when no prompt is open, so it is safe to call from
/// anywhere.
///
/// Prompts restore the terminal themselves when they end, when they are
/// interrupted with Ctrl-C (which they read as a key) or through
/// [`Term::interrupt`](super::Term::interrupt), and when the process panics.
/// A process that exits without waiting for an open prompt to return, for
/// example straight from a signal handler, must call this first.
pub fn restore() {
    if RAW_MODE.swap(false, Ordering::SeqCst) {
        let _ = Sink::Stderr.write(LEAVE_PROMPT);
        let _ = terminal::disable_raw_mode();
    }
}
