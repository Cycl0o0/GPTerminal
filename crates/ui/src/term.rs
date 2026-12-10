//! The output handle every command gets.
//!
//! A [`Term`] is resolved once at startup: what stdout and stderr can each
//! show, whether there is a keyboard to ask. Results are printed through
//! [`Term::out`], progress, prompts and diagnostics through [`Term::err`].
//! Nothing else in the program writes to the terminal, which is what lets a
//! spinner keep spinning and a prompt keep waiting under lines printed
//! meanwhile, from any thread.

#[cfg(any(test, feature = "test-util"))]
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::io::{self, IsTerminal, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use gpterminal_core::error::exit;
use gpterminal_core::settings::ThemeMode;
use gpterminal_core::{Env, Explain};
use ratatui::text::{Line, Span, Text};

use crate::ansi;
use crate::components::{Look, Render};
use crate::layout;
#[cfg(any(test, feature = "test-util"))]
use crate::style::ColorLevel;
use crate::style::{Caps, Glyphs, Role, Theme};

mod detect;
mod screen;
#[cfg(test)]
pub(crate) mod tests;

pub use detect::ColorChoice;
pub use screen::{LEAVE_PROMPT, restore};

use detect::Probe;
#[cfg(any(test, feature = "test-util"))]
use screen::Buffer;
pub(crate) use screen::PinId;
use screen::{RawMode, Screen, Sink, Stream};

/// The rows assumed when the terminal does not report its size.
const DEFAULT_ROWS: usize = 24;

/// The columns of the `^C` a terminal in line mode echoes for Ctrl-C.
const ECHOED_INTERRUPT: usize = 2;

/// The indent of a record's rows after its first: two more than the record.
const RECORD_HANG: usize = 4;

/// How long an open prompt waits for a key before it looks at whether it
/// should still be waiting: the terminal may have gone, or the prompt may
/// have been interrupted from another thread.
const TICK: Duration = Duration::from_millis(100);

/// Why an interactive component ended without an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dismissed {
    /// Esc.
    Escaped,
    /// Ctrl-C.
    Interrupted,
    /// The terminal stopped answering, or Ctrl-D was pressed on an empty
    /// input.
    EndOfInput,
    /// There is no terminal to show the question on or to read a key from.
    NoTerminal,
    /// The terminal is a dumb one (`TERM=dumb`): a list or an input line
    /// cannot be redrawn on it as the user types.
    DumbTerminal,
}

impl fmt::Display for Dismissed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Dismissed::Escaped => "cancelled",
            Dismissed::Interrupted => "interrupted",
            Dismissed::EndOfInput => "no answer",
            Dismissed::NoTerminal => "no terminal to ask on",
            Dismissed::DumbTerminal => "this terminal cannot redraw (TERM=dumb)",
        })
    }
}

impl Error for Dismissed {}

impl Explain for Dismissed {
    fn hint(&self) -> Option<String> {
        match self {
            Dismissed::NoTerminal => {
                Some("run the command in a terminal, or pass the answer as an argument".into())
            }
            Dismissed::DumbTerminal => {
                Some("set TERM to the terminal's own type, or pass the value as an argument".into())
            }
            _ => None,
        }
    }

    fn exit_code(&self) -> u8 {
        match self {
            Dismissed::Interrupted => exit::INTERRUPTED,
            _ => exit::FAILURE,
        }
    }
}

/// Where key presses come from.
enum Keys {
    /// Nowhere: every prompt takes its safe answer.
    Absent,
    /// stdin when it is a terminal, otherwise the controlling terminal.
    Terminal,
    #[cfg(any(test, feature = "test-util"))]
    Script(Mutex<VecDeque<Event>>),
}

#[cfg(any(test, feature = "test-util"))]
impl Keys {
    fn script(events: impl IntoIterator<Item = Event>) -> Keys {
        Keys::Script(Mutex::new(events.into_iter().collect()))
    }
}

/// What waiting for a key for a moment brought.
enum Tick {
    Event(Event),
    /// Nothing yet.
    Idle,
    /// Nothing will come any more.
    Closed,
}

struct Shared {
    out: Caps,
    err: Caps,
    /// stderr is a terminal that takes no cursor movement (`TERM=dumb`). A
    /// question can be printed on it once; nothing can be redrawn.
    err_dumb: bool,
    theme: ThemeMode,
    stdin_terminal: bool,
    keys: Keys,
    /// The streams are the process's own, so the terminal can be asked how
    /// large it is now. A capture has only the size it was given.
    resizable: bool,
    screen: Mutex<Screen>,
    /// Held by the prompt that is open: two at once would take each other's
    /// keys.
    asking: Mutex<()>,
    /// Set by [`Term::interrupt`] for the open prompt to find.
    interrupted: AtomicBool,
}

/// Cheap to clone; every clone writes to the same streams.
#[derive(Clone)]
pub struct Term {
    shared: Arc<Shared>,
}

impl fmt::Debug for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Term")
            .field("out", &self.shared.out)
            .field("err", &self.shared.err)
            .field("theme", &self.shared.theme)
            .field("stdin_terminal", &self.shared.stdin_terminal)
            .finish_non_exhaustive()
    }
}

/// Columns and rows, when the process has a terminal that reports them.
fn terminal_size() -> Option<(u16, u16)> {
    // `size` falls back to running `tput` on Unix; `window_size` asks the
    // terminal and nothing else, but does not exist for the Windows console.
    #[cfg(unix)]
    let size = crossterm::terminal::window_size()
        .ok()
        .map(|size| (size.columns, size.rows));
    #[cfg(not(unix))]
    let size = crossterm::terminal::size().ok();
    size.filter(|&(columns, rows)| columns > 0 && rows > 0)
}

/// Whether escape sequences written to the console are interpreted. On
/// Windows that is a console mode which has to be switched on first.
fn escapes_work() -> bool {
    #[cfg(windows)]
    let works = crossterm::ansi_support::supports_ansi();
    #[cfg(not(windows))]
    let works = true;
    works
}

/// Whether the process has a terminal to read keys from when stdin is not
/// one.
fn has_controlling_terminal() -> bool {
    let device = if cfg!(windows) { "CONIN$" } else { "/dev/tty" };
    std::fs::File::options()
        .read(true)
        .write(true)
        .open(device)
        .is_ok()
}

impl Term {
    /// Looks at the real stdin, stdout and stderr. `color` is the `--color`
    /// option and `theme` the `theme` setting.
    pub fn detect(env: &dyn Env, color: ColorChoice, theme: ThemeMode) -> Term {
        let stdin_terminal = io::stdin().is_terminal();
        let probe = |is_terminal: bool| {
            let terminal = is_terminal && escapes_work();
            Probe {
                terminal,
                columns: if terminal {
                    terminal_size().map(|(columns, _)| columns)
                } else {
                    None
                },
            }
        };
        let windows = cfg!(windows);
        let out = detect::caps(env, color, probe(io::stdout().is_terminal()), windows);
        let err_probe = probe(io::stderr().is_terminal());
        let err = detect::caps(env, color, err_probe, windows);
        let keys = if stdin_terminal || has_controlling_terminal() {
            Keys::Terminal
        } else {
            Keys::Absent
        };
        Term {
            shared: Arc::new(Shared {
                out,
                err,
                err_dumb: err_probe.terminal && !err.tty,
                theme: detect::theme_mode(env, theme),
                stdin_terminal,
                keys,
                resizable: true,
                screen: Mutex::new(Screen::new(Sink::Stdout, out.tty, Sink::Stderr, err.tty)),
                asking: Mutex::new(()),
                interrupted: AtomicBool::new(false),
            }),
        }
    }

    /// Where results go.
    pub fn out(&self) -> Printer<'_> {
        Printer {
            term: self,
            stream: Stream::Out,
        }
    }

    /// Where progress, prompts and diagnostics go.
    pub fn err(&self) -> Printer<'_> {
        Printer {
            term: self,
            stream: Stream::Err,
        }
    }

    /// The theme setting, with `auto` resolved where the terminal says what
    /// its background is.
    pub fn theme_mode(&self) -> ThemeMode {
        self.shared.theme
    }

    pub fn stdin_is_terminal(&self) -> bool {
        self.shared.stdin_terminal
    }

    /// A person is at the keyboard and stderr is a terminal that can redraw:
    /// a conversation, a wizard or a picker can run. False on a dumb terminal
    /// (`TERM=dumb`), where only a yes-or-no question can still be asked.
    pub fn is_interactive(&self) -> bool {
        self.shared.stdin_terminal && self.shared.err.tty
    }

    /// A yes-or-no question can be shown and a key read back. That holds
    /// when stdin is a pipe, since keys then come from the controlling
    /// terminal, and on a dumb terminal, where the question is printed once
    /// on a plain line.
    pub fn can_prompt(&self) -> bool {
        (self.shared.err.tty || self.shared.err_dumb) && !matches!(self.shared.keys, Keys::Absent)
    }

    /// Ends the prompt that is open, on whichever thread it waits, as if
    /// Ctrl-C had been pressed at it: it answers with its safe outcome and
    /// gives the terminal back. Nothing happens when no prompt is open.
    ///
    /// This is how a process that was told to stop (SIGTERM, SIGHUP, a
    /// cancelled operation) gets a blocked prompt out of the way before it
    /// saves its state and exits.
    pub fn interrupt(&self) {
        self.shared.interrupted.store(true, Ordering::SeqCst);
    }

    fn screen(&self) -> MutexGuard<'_, Screen> {
        // A panic while printing leaves nothing half-updated that matters
        // more than still being able to print.
        self.shared
            .screen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self, stream: Stream) -> Caps {
        match stream {
            Stream::Out => self.shared.out,
            Stream::Err => self.shared.err,
        }
    }

    /// Columns and rows of the terminal behind `stream` as they are now.
    fn size(&self, stream: Stream) -> (usize, usize) {
        let caps = self.snapshot(stream);
        let live = if self.shared.resizable && caps.tty {
            terminal_size()
        } else {
            None
        };
        match live {
            Some((columns, rows)) => (
                usize::from(columns.clamp(Caps::MIN_WIDTH, Caps::MAX_WIDTH)),
                usize::from(rows),
            ),
            None => (usize::from(caps.width), DEFAULT_ROWS),
        }
    }

    /// The columns and rows a frame may take on `stream`. One column stays
    /// free, since a line that fills the last column leaves some terminals
    /// with the cursor already wrapped. One row stays free so that a frame
    /// never scrolls its own first row away, where it could not be erased.
    fn frame_room(&self, stream: Stream) -> (usize, usize) {
        let (columns, rows) = self.size(stream);
        (columns.saturating_sub(1), rows.saturating_sub(1).max(1))
    }

    /// The columns of a pin's last line. A pin is drawn while the terminal
    /// is in its own line mode, which echoes Ctrl-C as `^C` where the cursor
    /// waits, at the end of that line. Two more columns than in a frame stay
    /// free there so that the echo never wraps: the cursor would then stand
    /// a row below where the next redraw starts, and a row of the old frame
    /// would stay on screen.
    fn pin_last_line_room(&self, stream: Stream) -> usize {
        let (columns, _) = self.frame_room(stream);
        columns.saturating_sub(ECHOED_INTERRUPT).max(1)
    }

    /// Whether the terminal is no longer there: its window was closed, or
    /// its connection dropped.
    fn terminal_gone(&self) -> bool {
        // macOS goes on describing a dead terminal as if it were alive and
        // still opens /dev/tty; what fails there is writing to it, even
        // writing nothing. Linux takes the controlling terminal away and
        // stops answering for the descriptor.
        let unseen = io::stderr().write(&[]).is_err();
        let unheard = if self.shared.stdin_terminal {
            !io::stdin().is_terminal()
        } else {
            !has_controlling_terminal()
        };
        unseen || unheard
    }

    fn tick(&self, wait: Duration) -> Tick {
        match &self.shared.keys {
            Keys::Absent => Tick::Closed,
            // Never a blocking read: once the terminal has hung up,
            // crossterm's reader spins on the dead descriptor and does not
            // return. A bounded poll does, and then the terminal can be
            // looked at.
            Keys::Terminal => match event::poll(wait) {
                Ok(true) => event::read().map_or(Tick::Closed, Tick::Event),
                Ok(false) if self.terminal_gone() => Tick::Closed,
                Ok(false) => Tick::Idle,
                Err(_) => Tick::Closed,
            },
            #[cfg(any(test, feature = "test-util"))]
            Keys::Script(events) => events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .map_or(Tick::Closed, Tick::Event),
        }
    }

    /// Waits for the next key or paste. `Ok(None)` is an event that is not
    /// an answer, such as a resize: the frame is drawn again.
    fn next_input(&self) -> Result<Option<Input>, Dismissed> {
        loop {
            if self.shared.interrupted.swap(false, Ordering::SeqCst) {
                return Err(Dismissed::Interrupted);
            }
            match self.tick(TICK) {
                Tick::Idle => {}
                Tick::Closed => return Err(Dismissed::EndOfInput),
                Tick::Event(Event::Key(key)) if key.kind == KeyEventKind::Release => {}
                Tick::Event(Event::Key(key)) if is_interrupt(&key) => {
                    return Err(Dismissed::Interrupted);
                }
                Tick::Event(Event::Key(key)) => return Ok(Some(Input::Key(key))),
                Tick::Event(Event::Paste(text)) => return Ok(Some(Input::Paste(text))),
                Tick::Event(_) => return Ok(None),
            }
        }
    }

    /// Throws away what was typed before now. A key pressed while the
    /// program was still working was not an answer to a question the user
    /// had not seen yet.
    fn discard_pending_input(&self) {
        if matches!(self.shared.keys, Keys::Terminal) {
            // Not zero: crossterm's terminal reader returns at once, without
            // looking, when it is given no time at all.
            while matches!(event::poll(Duration::from_millis(1)), Ok(true)) {
                if event::read().is_err() {
                    break;
                }
            }
        }
    }

    /// Leaves the one-line record of how an interaction ended. On a
    /// terminal narrower than the record, it goes on in indented rows of
    /// its own instead of wrapping at the edge, where its tail would stand
    /// at the start of a row as if it were something else.
    fn leave_record<I: Interaction>(&self, interaction: &I, output: &I::Output) {
        let printer = self.err();
        let look = printer.look();
        let record = interaction.record(output, &look);
        let rows = layout::wrap_line(
            &record,
            look.width().saturating_sub(1).max(1),
            RECORD_HANG,
            layout::Breaks::Words,
        );
        // A record that cannot be written changes nothing about the answer.
        let _ = printer.text(Text::from(rows));
    }

    /// Runs an interactive component to its end and leaves its one-line
    /// record in the scrollback. Fails closed: without a terminal, or when
    /// the terminal stops answering, the component's own safe outcome is
    /// returned.
    ///
    /// The screen is locked only while something is drawn, so other threads
    /// keep printing while the question waits; their lines appear above it.
    pub(crate) fn interact<I: Interaction>(&self, interaction: &mut I) -> I::Output {
        let caps = self.shared.err;
        let output = if !self.can_prompt() {
            interaction.dismissed(Dismissed::NoTerminal)
        } else {
            let _asking = self
                .shared
                .asking
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // An interruption is for the prompt that was open when it came.
            self.shared.interrupted.store(false, Ordering::SeqCst);
            if caps.tty {
                self.ask_in_place(interaction)
            } else if I::ONE_KEY {
                self.ask_on_a_plain_line(interaction)
            } else {
                interaction.dismissed(Dismissed::DumbTerminal)
            }
        };
        self.leave_record(interaction, &output);
        output
    }

    /// Shows the interaction as a frame at the bottom of the terminal,
    /// redrawn after every key, and erases it once there is an answer.
    fn ask_in_place<I: Interaction>(&self, interaction: &mut I) -> I::Output {
        let caps = self.shared.err;
        let Ok(open) = OpenPrompt::open(self, I::HIDES_CURSOR) else {
            return interaction.dismissed(Dismissed::NoTerminal);
        };
        self.discard_pending_input();
        let output = loop {
            let (fit, rows) = self.frame_room(Stream::Err);
            let look = Look::sized(caps.theme(self.shared.theme), caps.glyphs(), fit);
            let frame = interaction.frame(&look, rows);
            // The interaction was told how many rows there are. Should it
            // still return more, the last ones are shown: rows that scrolled
            // away could never be erased.
            let skipped = frame.lines.len().saturating_sub(rows);
            let lines = frame.lines[skipped..]
                .iter()
                .map(|line| {
                    let line = layout::truncate(line, fit, look.glyphs.ellipsis);
                    ansi::line_to_ansi(&line, &caps)
                })
                .collect();
            let caret = frame
                .caret
                .map(|(row, column)| (row.saturating_sub(skipped), column));
            if self.screen().set_pin(open.pin, lines, caret).is_err() {
                break interaction.dismissed(Dismissed::NoTerminal);
            }
            match self.next_input() {
                Err(why) => break interaction.dismissed(why),
                Ok(None) => {}
                Ok(Some(input)) => {
                    if let Some(output) = interaction.on_input(input) {
                        break output;
                    }
                }
            }
        };
        if I::TAKES_TEXT {
            // The rest of a paste must not become the answer to the next
            // question, or a command typed at the shell.
            self.discard_pending_input();
        }
        output
    }

    /// Asks on a terminal that cannot redraw. The question is printed once
    /// and the terminal is left in its own line mode, which echoes what is
    /// typed and sends it when Enter is pressed: an Emacs shell buffer does
    /// that whatever mode it is asked for. The first key of that line is
    /// the answer.
    fn ask_on_a_plain_line<I: Interaction>(&self, interaction: &mut I) -> I::Output {
        let caps = self.shared.err;
        let look = Look::new(&caps, self.shared.theme);
        let question: Vec<String> = interaction
            .frame(&look, usize::MAX)
            .lines
            .iter()
            .map(|line| ansi::line_to_ansi(line, &caps))
            .collect();
        let asked = self
            .screen()
            .write(Stream::Err, question.join("\n").as_bytes());
        if asked.is_err() {
            return interaction.dismissed(Dismissed::NoTerminal);
        }
        self.discard_pending_input();
        let mut line_ended = false;
        let output = loop {
            match self.next_input() {
                Err(why) => break interaction.dismissed(why),
                Ok(None) => {}
                Ok(Some(input)) => {
                    line_ended = matches!(&input, Input::Key(key) if key.code == KeyCode::Enter);
                    if let Some(output) = interaction.on_input(input) {
                        break output;
                    }
                }
            }
        };
        // What follows the answer on its line answers nothing.
        while !line_ended {
            match self.tick(Duration::from_millis(1)) {
                Tick::Event(Event::Key(key)) if key.code == KeyCode::Enter => line_ended = true,
                Tick::Event(_) => {}
                Tick::Idle | Tick::Closed => break,
            }
        }
        if !line_ended {
            // No Enter was echoed, so the cursor still stands after the
            // question.
            let _ = self.screen().write(Stream::Err, b"\n");
        }
        output
    }
}

/// A prompt on the terminal: its pinned frame, and raw mode when the keys
/// are a real terminal's. Dropping it erases the frame and gives the
/// terminal back, also when the interaction panics.
struct OpenPrompt<'a> {
    term: &'a Term,
    pin: PinId,
    raw: Option<RawMode>,
}

impl<'a> OpenPrompt<'a> {
    fn open(term: &'a Term, hide_cursor: bool) -> io::Result<OpenPrompt<'a>> {
        let mut screen = term.screen();
        let raw = match term.shared.keys {
            Keys::Terminal => Some(RawMode::enter(hide_cursor)?),
            _ => None,
        };
        screen.set_raw(raw.is_some());
        let pin = screen.pin(Stream::Err, true);
        Ok(OpenPrompt { term, pin, raw })
    }
}

impl Drop for OpenPrompt<'_> {
    fn drop(&mut self) {
        let mut screen = self.term.screen();
        let _ = screen.unpin(self.pin);
        // Under the same lock, so that nothing is printed between the
        // terminal leaving raw mode and the screen knowing it has.
        self.raw = None;
        screen.set_raw(false);
    }
}

const SHORTCUT_KEYS: KeyModifiers = KeyModifiers::CONTROL.union(KeyModifiers::ALT);

fn is_interrupt(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('c')
        && key.modifiers.intersection(SHORTCUT_KEYS) == KeyModifiers::CONTROL
}

/// The character a key press types, if it types one. A character held with
/// Ctrl or Alt is a shortcut, not text.
///
/// The Windows console is the exception. It reports AltGr as Ctrl and Alt
/// held together, and on many keyboard layouts that is how `@`, `\`, `{`,
/// `[`, `|` and `~` are typed.
pub(crate) fn typed_char(key: &KeyEvent) -> Option<char> {
    typed_char_on(key, cfg!(windows))
}

/// `windows` is a parameter so the AltGr rule is tested on every platform.
fn typed_char_on(key: &KeyEvent, windows: bool) -> Option<char> {
    let KeyCode::Char(typed) = key.code else {
        return None;
    };
    let held = key.modifiers.intersection(SHORTCUT_KEYS);
    let alt_gr = windows && held == SHORTCUT_KEYS;
    (held.is_empty() || alt_gr).then_some(typed)
}

/// What an interactive component shows while it waits.
pub(crate) struct Frame {
    pub lines: Vec<Line<'static>>,
    /// Row and column, within the frame, where the cursor waits; the end of
    /// the last line when `None`.
    pub caret: Option<(usize, usize)>,
}

pub(crate) enum Input {
    Key(KeyEvent),
    Paste(String),
}

/// A question that owns the bottom of the terminal until it is answered.
/// Ctrl-C is handled by the driver and always dismisses.
pub(crate) trait Interaction {
    type Output;

    /// The cursor would only distract: nothing is typed at its position.
    const HIDES_CURSOR: bool = false;
    /// Free text is typed or pasted in.
    const TAKES_TEXT: bool = false;
    /// One key answers and the frame never changes, so the question can
    /// also be asked on a terminal that cannot redraw.
    const ONE_KEY: bool = false;

    /// What to show now, in at most `rows` rows.
    fn frame(&mut self, look: &Look, rows: usize) -> Frame;

    /// Takes one key or paste; `Some` ends the interaction.
    fn on_input(&mut self, input: Input) -> Option<Self::Output>;

    /// The outcome when no answer can be had.
    fn dismissed(&self, why: Dismissed) -> Self::Output;

    /// The line that replaces the frame and stays in the scrollback.
    fn record(&self, output: &Self::Output, look: &Look) -> Line<'static>;
}

/// Writes to one of the two streams.
#[derive(Clone, Copy)]
pub struct Printer<'a> {
    term: &'a Term,
    stream: Stream,
}

impl<'a> Printer<'a> {
    /// What the stream can show, with the width the terminal has now.
    pub fn caps(&self) -> Caps {
        let snapshot = self.term.snapshot(self.stream);
        let (columns, _) = self.term.size(self.stream);
        Caps {
            width: u16::try_from(columns).unwrap_or(snapshot.width),
            ..snapshot
        }
    }

    pub fn theme(&self) -> Theme {
        self.term
            .snapshot(self.stream)
            .theme(self.term.shared.theme)
    }

    pub fn glyphs(&self) -> &'static Glyphs {
        self.term.snapshot(self.stream).glyphs()
    }

    /// What components need to draw themselves for this stream.
    pub fn look(&self) -> Look {
        Look::new(&self.caps(), self.term.shared.theme)
    }

    fn write(&self, mut lines: Vec<String>) -> io::Result<()> {
        lines.push(String::new());
        self.term
            .screen()
            .write(self.stream, lines.join("\n").as_bytes())
    }

    /// One line and its line ending. A line break inside `line` does not
    /// start a second line, it is shown as `\n`; [`Printer::text`] prints
    /// text of several lines.
    pub fn line<'l>(&self, line: impl Into<Text<'l>>) -> io::Result<()> {
        let caps = self.term.snapshot(self.stream);
        self.write(vec![ansi::line_to_ansi(&layout::one_line(line), &caps)])
    }

    /// Every line of `text`, each with its line ending.
    pub fn text<'t>(&self, text: impl Into<Text<'t>>) -> io::Result<()> {
        let caps = self.term.snapshot(self.stream);
        let lines = ansi::text_to_ansi(&text.into(), &caps);
        if lines.is_empty() {
            return Ok(());
        }
        self.write(lines)
    }

    pub fn blank(&self) -> io::Result<()> {
        self.write(vec![String::new()])
    }

    /// One line in a single role.
    pub fn styled(&self, role: Role, text: &str) -> io::Result<()> {
        self.line(Span::styled(text, self.theme().style(role)))
    }

    pub fn show(&self, component: &dyn Render) -> io::Result<()> {
        self.text(component.render(&self.look()))
    }

    /// Text as it arrives, with no line ending added: a model's answer
    /// streamed into a pipe, for instance. Line breaks in `text` are kept,
    /// a CRLF pair as a plain line break; other control characters are made
    /// visible like everywhere else.
    pub fn fragment(&self, text: &str) -> io::Result<()> {
        let mut screen = self.term.screen();
        // A carriage return belongs to a line break only when a line feed
        // follows it, and the two can arrive in different fragments. One
        // that ends a fragment waits for the next to tell.
        let mut pending = String::with_capacity(text.len() + 1);
        if std::mem::take(screen.held_return(self.stream)) {
            pending.push('\r');
        }
        pending.push_str(text);
        let holds_return = pending.ends_with('\r');
        if holds_return {
            pending.pop();
        }
        let pending = pending.replace("\r\n", "\n");
        let safe: Vec<_> = pending.split('\n').map(ansi::printable).collect();
        let written = screen.write(self.stream, safe.join("\n").as_bytes());
        *screen.held_return(self.stream) = holds_return;
        written
    }

    /// Bytes that must arrive exactly as they are: the output of a command
    /// the user ran, a generated script, binary data. Nothing is escaped, so
    /// this is never the way to print text the program composed from model
    /// or file content.
    pub fn raw_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        self.term.screen().write(self.stream, bytes)
    }

    /// A block at the bottom of the terminal that can be redrawn in place:
    /// the unfinished tail of a streamed answer. Lines printed meanwhile
    /// appear above it.
    pub fn live(&self) -> Live<'a> {
        Live {
            printer: *self,
            pin: None,
        }
    }

    /// The look for the last line of a [`Live`] block or a spinner, which is
    /// narrower than the look for printed lines: the cursor waits at its end,
    /// where a terminal echoes Ctrl-C. Lines above it have one column more.
    pub fn pinned_look(&self) -> Look {
        let fit = self.term.pin_last_line_room(self.stream);
        Look::sized(self.theme(), self.glyphs(), fit)
    }

    pub(crate) fn pin(&self) -> Option<PinId> {
        self.term
            .snapshot(self.stream)
            .tty
            .then(|| self.term.screen().pin(self.stream, false))
    }

    /// Sets what a pin shows, cut to what fits the terminal: each line to
    /// the width, the block to its last rows.
    pub(crate) fn set_pin(&self, pin: PinId, text: &Text<'_>) {
        let caps = self.term.snapshot(self.stream);
        let (fit, visible) = self.term.frame_room(self.stream);
        let last_fit = self.term.pin_last_line_room(self.stream);
        let skipped = text.lines.len().saturating_sub(visible);
        let last = text.lines.len().saturating_sub(1);
        let lines = text.lines[skipped..]
            .iter()
            .zip(skipped..)
            .map(|(line, index)| {
                let fit = if index == last { last_fit } else { fit };
                let line = line.clone().patch_style(text.style);
                let line = layout::truncate(&line, fit, caps.glyphs().ellipsis);
                ansi::line_to_ansi(&line, &caps)
            })
            .collect();
        // A spinner or a streamed tail that cannot be drawn is not worth
        // failing the operation it decorates.
        let _ = self.term.screen().set_pin(pin, lines, None);
    }

    pub(crate) fn unpin(&self, pin: PinId) {
        let _ = self.term.screen().unpin(pin);
    }
}

/// See [`Printer::live`]. On a stream that is not a terminal nothing is
/// drawn; print the finished text once it is complete.
pub struct Live<'a> {
    printer: Printer<'a>,
    pin: Option<PinId>,
}

impl Live<'_> {
    /// Replaces the block. A block taller than the terminal shows its last
    /// rows, since rows that scrolled away cannot be redrawn.
    pub fn update(&mut self, text: &Text<'_>) {
        if self.pin.is_none() {
            self.pin = self.printer.pin();
        }
        if let Some(pin) = self.pin {
            self.printer.set_pin(pin, text);
        }
    }

    /// Erases the block.
    pub fn clear(&mut self) {
        if let Some(pin) = self.pin.take() {
            self.printer.unpin(pin);
        }
    }
}

impl Drop for Live<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

/// A [`Term`] that writes into memory, for tests: what a command printed is
/// read back with [`Capture::out`] and [`Capture::err`].
#[cfg(any(test, feature = "test-util"))]
pub struct Capture {
    term: Term,
    out: Buffer,
    err: Buffer,
}

#[cfg(any(test, feature = "test-util"))]
impl Capture {
    /// Without a keyboard: every prompt takes its safe answer.
    pub fn new(out: Caps, err: Caps) -> Capture {
        Capture::build(out, err, Keys::Absent, false, false)
    }

    /// Both streams as pipes: no colour, no wrapping, Unicode glyphs.
    pub fn plain() -> Capture {
        let pipe = Caps::new(ColorLevel::None, true, None, false);
        Capture::new(pipe, pipe)
    }

    /// With the keys a person would press, in order, and stdin a terminal.
    /// Prompts are answered from the keys when `err` is a terminal, and take
    /// their safe answer once the keys run out.
    pub fn with_keys<K: Into<KeyEvent>>(
        out: Caps,
        err: Caps,
        keys: impl IntoIterator<Item = K>,
    ) -> Capture {
        Capture::with_events(out, err, keys.into_iter().map(|key| Event::Key(key.into())))
    }

    /// Like [`Capture::with_keys`], but stdin is a pipe that carries data:
    /// the keys are pressed on the controlling terminal, which is where a
    /// prompt reads them then.
    pub fn with_terminal_keys<K: Into<KeyEvent>>(
        out: Caps,
        err: Caps,
        keys: impl IntoIterator<Item = K>,
    ) -> Capture {
        let keys = keys.into_iter().map(|key| Event::Key(key.into()));
        Capture::build(out, err, Keys::script(keys), false, false)
    }

    pub(crate) fn with_events(
        out: Caps,
        err: Caps,
        events: impl IntoIterator<Item = Event>,
    ) -> Capture {
        Capture::build(out, err, Keys::script(events), true, false)
    }

    /// stderr as a dumb terminal (`TERM=dumb`) with a keyboard.
    #[cfg(test)]
    pub(crate) fn dumb(events: impl IntoIterator<Item = Event>) -> Capture {
        let pipe = Caps::new(ColorLevel::None, true, None, false);
        Capture::build(pipe, pipe, Keys::script(events), true, true)
    }

    fn build(out: Caps, err: Caps, keys: Keys, stdin_terminal: bool, err_dumb: bool) -> Capture {
        let out_buffer = Buffer::default();
        let err_buffer = Buffer::default();
        let screen = Screen::new(
            Sink::Buffer(out_buffer.clone()),
            out.tty,
            Sink::Buffer(err_buffer.clone()),
            err.tty,
        );
        Capture {
            term: Term {
                shared: Arc::new(Shared {
                    out,
                    err,
                    err_dumb,
                    theme: ThemeMode::Auto,
                    stdin_terminal,
                    keys,
                    resizable: false,
                    screen: Mutex::new(screen),
                    asking: Mutex::new(()),
                    interrupted: AtomicBool::new(false),
                }),
            },
            out: out_buffer,
            err: err_buffer,
        }
    }

    pub fn term(&self) -> &Term {
        &self.term
    }

    fn read(buffer: &Buffer) -> String {
        String::from_utf8_lossy(&buffer.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }

    /// Everything written to stdout so far.
    pub fn out(&self) -> String {
        Capture::read(&self.out)
    }

    /// Everything written to stderr so far.
    pub fn err(&self) -> String {
        Capture::read(&self.err)
    }
}
