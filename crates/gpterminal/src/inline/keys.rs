//! The keyboard while a turn runs.
//!
//! Esc cancels a turn. Hearing it means reading the terminal's keys as they
//! are pressed, on a thread of its own, for as long as the turn lasts, and
//! giving the keys up whenever an approval prompt wants them: two readers
//! would take each other's keys. What is typed meanwhile is the start of
//! the user's next message and is kept for the caller's editor.
//!
//! On Unix the terminal is taken out of line mode for that, and only out of
//! line mode. Ctrl-C still reaches the process as the interrupt the rest of
//! the program handles, and the terminal's output processing stays, so
//! lines printed meanwhile still start at the left edge.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio_util::sync::CancellationToken;

use self::quiet::Quiet;
use super::{Shared, Stop, lock};

/// How long the listener waits for a key before it looks at whether it
/// should still be listening. Not zero: the terminal reader does not look
/// at the terminal at all when it is given no time. Short, because this is
/// how long a cancelled turn leaves the terminal out of line mode, and a
/// process told twice to stop exits without waiting for anybody.
const TICK: Duration = Duration::from_millis(10);

/// Where the keys that cancel a turn come from.
pub(super) enum Source {
    /// Nowhere: a turn ends through its token only.
    Off,
    /// The terminal the process was started on.
    Terminal,
    /// The keys of one turn, pressed by a test.
    #[cfg(test)]
    Script(Script),
}

/// Called with how long it may wait; `None` when no key was pressed.
#[cfg(test)]
pub(super) type Script = Box<dyn FnMut(Duration) -> Option<KeyEvent> + Send>;

/// One reader of the keys at a time: the listener between prompts, a
/// prompt while it is open.
#[derive(Default)]
pub(super) struct Keyboard {
    readers: Mutex<Readers>,
    changed: Condvar,
    /// What was typed while the listener had the keys.
    typed: Mutex<String>,
}

#[derive(Default)]
struct Readers {
    /// Prompts open or waiting to open.
    prompts: usize,
    /// The listener is reading, or changing the terminal's mode.
    listening: bool,
}

impl Keyboard {
    /// Takes the keys for a prompt, once the listener has let go of them.
    /// The listener stays away for as long as the guard lives.
    pub(super) fn prompt(&self) -> Prompting<'_> {
        let mut readers = lock(&self.readers);
        readers.prompts += 1;
        while readers.listening {
            readers = self
                .changed
                .wait(readers)
                .unwrap_or_else(PoisonError::into_inner);
        }
        // What was typed before the question appeared was not typed at it.
        // It is discarded, not handed on afterwards as if the
        // question had never come between.
        lock(&self.typed).clear();
        Prompting(self)
    }

    /// Keeps what `key` types. Enter is a line end inside a message and
    /// never its beginning; Backspace takes back the last character.
    fn keep(&self, key: &KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let mut typed = lock(&self.typed);
        match key.code {
            KeyCode::Char(c) if types_text(key.modifiers) => typed.push(c),
            KeyCode::Enter if !typed.is_empty() => typed.push('\n'),
            KeyCode::Backspace => {
                typed.pop();
            }
            _ => {}
        }
    }

    /// Hands over what was typed since the last prompt, without the line
    /// ends it closes with: the editor it goes to is where it is sent from.
    pub(super) fn take_typed(&self) -> String {
        let mut typed = std::mem::take(&mut *lock(&self.typed));
        typed.truncate(typed.trim_end_matches('\n').len());
        typed
    }

    /// Takes the keys for the listener, once no prompt is open.
    fn listen(&self) -> Listening<'_> {
        let mut readers = lock(&self.readers);
        while readers.prompts > 0 {
            readers = self
                .changed
                .wait(readers)
                .unwrap_or_else(PoisonError::into_inner);
        }
        readers.listening = true;
        Listening(self)
    }
}

pub(super) struct Prompting<'a>(&'a Keyboard);

impl Drop for Prompting<'_> {
    fn drop(&mut self) {
        lock(&self.0.readers).prompts -= 1;
        self.0.changed.notify_all();
    }
}

struct Listening<'a>(&'a Keyboard);

impl Drop for Listening<'_> {
    fn drop(&mut self) {
        lock(&self.0.readers).listening = false;
        self.0.changed.notify_all();
    }
}

/// What listening for a moment brought.
enum Heard {
    Key(KeyEvent),
    Nothing,
    /// No key will come any more.
    Closed,
}

const SHORTCUT_KEYS: KeyModifiers = KeyModifiers::CONTROL.union(KeyModifiers::ALT);

/// Whether a character key pressed with `modifiers` types its character. A
/// character held with Ctrl or Alt is a shortcut, except on the Windows
/// console, which reports AltGr as the two held together.
fn types_text(modifiers: KeyModifiers) -> bool {
    let held = modifiers.intersection(SHORTCUT_KEYS);
    held.is_empty() || (cfg!(windows) && held == SHORTCUT_KEYS)
}

/// How `key` ends the turn, if it does: Esc and its 3.x alias Ctrl-X, and
/// Ctrl-C where the terminal hands it over as a key instead of interrupting
/// the process.
fn cancels(key: &KeyEvent) -> Option<Stop> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let control = key.modifiers.intersection(SHORTCUT_KEYS) == KeyModifiers::CONTROL;
    match key.code {
        KeyCode::Esc => Some(Stop::Escape),
        KeyCode::Char('x') if control => Some(Stop::Escape),
        KeyCode::Char('c') if control => Some(Stop::Interrupt),
        _ => None,
    }
}

fn terminal_key(wait: Duration) -> Heard {
    match event::poll(wait) {
        Ok(false) => Heard::Nothing,
        Ok(true) => match event::read() {
            Ok(Event::Key(key)) => Heard::Key(key),
            Ok(_) => Heard::Nothing,
            Err(_) => Heard::Closed,
        },
        Err(_) => Heard::Closed,
    }
}

/// Listens until the turn is `over` or a key ends it, and says which way
/// that key ends it. Every other key is kept as typed.
fn hear(
    keyboard: &Keyboard,
    over: impl Fn() -> bool,
    mut next: impl FnMut(Duration) -> Heard,
) -> Option<Stop> {
    while !over() {
        let _keys = keyboard.listen();
        // A prompt may have been open for minutes.
        if over() {
            break;
        }
        match next(TICK) {
            Heard::Key(key) => match cancels(&key) {
                Some(stop) => return Some(stop),
                // While the keys are still the listener's: a prompt that
                // opens next discards what was typed before it.
                None => keyboard.keep(&key),
            },
            Heard::Nothing => {}
            Heard::Closed => break,
        }
    }
    None
}

/// The thread that listens while a turn runs. Dropping it ends the
/// listening and gives the terminal its line mode back.
pub(super) struct Listener {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Starts listening for the keys that cancel `cancel`'s turn; `None`
    /// when the front end does not listen.
    pub(super) fn start(shared: &Arc<Shared>, cancel: &CancellationToken) -> Option<Listener> {
        let stop = Arc::new(AtomicBool::new(false));
        let work: Box<dyn FnOnce() + Send> = {
            let shared = Arc::clone(shared);
            let over = {
                let (stop, cancel) = (Arc::clone(&stop), cancel.clone());
                move || stop.load(Ordering::SeqCst) || cancel.is_cancelled()
            };
            let mut source = lock(&shared.keys);
            match &mut *source {
                Source::Off => return None,
                Source::Terminal => {
                    drop(source);
                    Box::new(move || {
                        let keyboard = &shared.keyboard;
                        let quiet = {
                            let _keys = keyboard.listen();
                            Quiet::enter(&shared.interrupts)
                        };
                        // No terminal, or not this job's to read: the turn
                        // runs without the key.
                        let Ok(quiet) = quiet else {
                            return;
                        };
                        if let Some(why) = hear(keyboard, over, terminal_key) {
                            shared.stop_turn(why);
                        }
                        // A prompt that opened meanwhile holds the terminal
                        // in its own mode and puts back the one it found,
                        // which is ours. Ours is undone after it has.
                        let _keys = keyboard.listen();
                        quiet.leave();
                    })
                }
                #[cfg(test)]
                Source::Script(_) => {
                    let Source::Script(mut script) = std::mem::replace(&mut *source, Source::Off)
                    else {
                        return None;
                    };
                    drop(source);
                    Box::new(move || {
                        let heard = hear(&shared.keyboard, over, |wait| {
                            script(wait).map_or(Heard::Nothing, Heard::Key)
                        });
                        if let Some(why) = heard {
                            shared.stop_turn(why);
                        }
                    })
                }
            }
        };
        Some(Listener {
            stop,
            thread: Some(thread::spawn(work)),
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            // It notices within a tick. One that panicked has dropped what
            // it held on its way out.
            let _ = thread.join();
        }
    }
}

#[cfg(unix)]
mod quiet {
    use std::fs::File;
    use std::io::{self, IsTerminal as _};
    use std::os::fd::{AsFd, BorrowedFd};
    use std::sync::Mutex;

    use nix::sys::termios::{
        self, _POSIX_VDISABLE, LocalFlags, SetArg, SpecialCharacterIndices, Termios,
    };
    use nix::unistd;

    use crate::inline::lock;
    use crate::interrupt::{Interrupts, OnLeave};

    /// The keys that end or stop the process where it stands: quit, suspend
    /// and, where there is one, the suspend that waits for the key to be
    /// read.
    const STOPPING_KEYS: &[SpecialCharacterIndices] = &[
        SpecialCharacterIndices::VQUIT,
        SpecialCharacterIndices::VSUSP,
        #[cfg(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        SpecialCharacterIndices::VDSUSP,
    ];

    /// The terminal keys are read from: stdin when it is one, otherwise the
    /// controlling terminal, as for the prompts.
    enum Tty {
        Stdin(io::Stdin),
        Device(File),
    }

    impl AsFd for Tty {
        fn as_fd(&self) -> BorrowedFd<'_> {
            match self {
                Tty::Stdin(stdin) => stdin.as_fd(),
                Tty::Device(device) => device.as_fd(),
            }
        }
    }

    impl Tty {
        fn try_clone(&self) -> io::Result<Tty> {
            Ok(match self {
                Tty::Stdin(_) => Tty::Stdin(io::stdin()),
                Tty::Device(device) => Tty::Device(device.try_clone()?),
            })
        }
    }

    /// The terminal with line editing and echo off, until dropped: a key
    /// arrives when it is pressed and is not printed into the answer.
    pub(super) struct Quiet {
        tty: Tty,
        before: Termios,
        /// A process ended from a signal handler drops nothing, so the
        /// modes are also put back from there for as long as this lives.
        _on_leave: OnLeave,
    }

    impl Quiet {
        pub(super) fn enter(interrupts: &Interrupts) -> io::Result<Quiet> {
            let stdin = io::stdin();
            let tty = if stdin.is_terminal() {
                Tty::Stdin(stdin)
            } else {
                Tty::Device(File::options().read(true).write(true).open("/dev/tty")?)
            };
            // The terminal stops a background job that changes its modes or
            // reads from it.
            if unistd::tcgetpgrp(&tty)? != unistd::getpgrp() {
                return Err(io::Error::other(
                    "the process is not the terminal's foreground job",
                ));
            }
            Quiet::on(tty, interrupts)
        }

        fn on(tty: Tty, interrupts: &Interrupts) -> io::Result<Quiet> {
            let before = termios::tcgetattr(&tty)?;
            let restore = {
                let tty = tty.try_clone()?;
                let before = Mutex::new(before.clone());
                move || {
                    let _ = termios::tcsetattr(&tty, SetArg::TCSANOW, &lock(&before));
                }
            };
            let mut quiet = before.clone();
            quiet
                .local_flags
                .remove(LocalFlags::ICANON | LocalFlags::ECHO);
            quiet.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
            quiet.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
            // A process that Ctrl-\ ends or Ctrl-Z stops never gives the
            // terminal these modes back, and one that is continued finds
            // them undone by its shell and hears no key any more. So those
            // are plain keys here, as they are at every prompt. Ctrl-C
            // stays the interrupt the program handles.
            for key in STOPPING_KEYS {
                quiet.control_chars[*key as usize] = _POSIX_VDISABLE;
            }
            termios::tcsetattr(&tty, SetArg::TCSANOW, &quiet)?;
            Ok(Quiet {
                tty,
                before,
                _on_leave: interrupts.on_leave(restore),
            })
        }

        /// Gives the terminal back the modes it had.
        pub(super) fn leave(self) {}
    }

    impl Drop for Quiet {
        fn drop(&mut self) {
            let _ = termios::tcsetattr(&self.tty, SetArg::TCSANOW, &self.before);
        }
    }

    #[cfg(test)]
    mod tests {
        use nix::pty::openpty;

        use super::*;

        /// On a terminal of the test's own: the modes of the one the tests
        /// were started on are nobody's to change.
        #[test]
        fn the_quiet_terminal_keeps_the_interrupt_and_no_other_key_that_stops_the_process() {
            let pty = openpty(None, None).expect("a pseudoterminal");
            let seen = pty.slave.try_clone().expect("a second handle");
            let modes = || termios::tcgetattr(&seen).expect("the terminal's modes");
            let before = modes();
            let line_mode = LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ISIG;
            assert!(before.local_flags.contains(line_mode), "{before:?}");
            let suspend = SpecialCharacterIndices::VSUSP as usize;
            assert_ne!(before.control_chars[suspend], _POSIX_VDISABLE);

            let interrupts = Interrupts::new();
            let quiet =
                Quiet::on(Tty::Device(File::from(pty.slave)), &interrupts).expect("the quiet mode");
            let during = modes();
            assert!(
                !during
                    .local_flags
                    .intersects(LocalFlags::ICANON | LocalFlags::ECHO)
            );
            // Ctrl-C is still the signal the program handles, and what is
            // printed still starts at the left edge.
            assert!(during.local_flags.contains(LocalFlags::ISIG));
            let interrupt = SpecialCharacterIndices::VINTR as usize;
            assert_eq!(
                during.control_chars[interrupt],
                before.control_chars[interrupt]
            );
            assert_eq!(during.output_flags, before.output_flags);
            for key in STOPPING_KEYS {
                assert_eq!(
                    during.control_chars[*key as usize], _POSIX_VDISABLE,
                    "{key:?}"
                );
            }

            // Not the whole of the modes: a terminal that is put back into
            // line mode may note that for itself in a flag of its own.
            let is_back = || {
                let after = modes();
                assert!(after.local_flags.contains(line_mode), "{after:?}");
                assert_eq!(after.control_chars, before.control_chars);
            };
            // A process that a second signal ends puts the modes back too.
            interrupts.restore();
            is_back();

            termios::tcsetattr(&seen, SetArg::TCSANOW, &during).expect("quiet again");
            quiet.leave();
            is_back();

            // Once it is left, nothing of it is put back any more.
            termios::tcsetattr(&seen, SetArg::TCSANOW, &during).expect("quiet again");
            interrupts.restore();
            assert!(!modes().local_flags.contains(LocalFlags::ICANON));
        }
    }
}

#[cfg(not(unix))]
mod quiet {
    use std::io;

    use crate::interrupt::Interrupts;

    /// The Windows console hands over every key as an input record whatever
    /// its line mode is, and prints none of them while nothing reads a
    /// line: there is no mode to change.
    pub(super) struct Quiet;

    impl Quiet {
        pub(super) fn enter(_: &Interrupts) -> io::Result<Quiet> {
            Ok(Quiet)
        }

        pub(super) fn leave(self) {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn typed(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::NONE)
    }

    /// Listens to `keys` and then to nothing, until a key ends the turn or
    /// the keys are gone.
    fn hear_all(keyboard: &Keyboard, keys: impl IntoIterator<Item = KeyEvent>) -> Option<Stop> {
        let mut keys: VecDeque<KeyEvent> = keys.into_iter().collect();
        hear(
            keyboard,
            || false,
            |_| keys.pop_front().map_or(Heard::Closed, Heard::Key),
        )
    }

    #[test]
    fn escape_and_its_alias_cancel_ctrl_c_interrupts_and_nothing_typed_does_either() {
        for (pressed, stop) in [
            (key(KeyCode::Esc, KeyModifiers::NONE), Stop::Escape),
            (key(KeyCode::Char('x'), KeyModifiers::CONTROL), Stop::Escape),
            (
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                Stop::Interrupt,
            ),
        ] {
            assert_eq!(cancels(&pressed), Some(stop), "{pressed:?}");
        }
        for other in [
            typed('c'),
            typed('x'),
            key(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            key(KeyCode::Enter, KeyModifiers::NONE),
            typed('q'),
            key(KeyCode::Up, KeyModifiers::NONE),
            // What the keys that quit and suspend arrive as once the
            // terminal no longer acts on them.
            key(KeyCode::Char('4'), KeyModifiers::CONTROL),
            key(KeyCode::Char('z'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(cancels(&other), None, "{other:?}");
        }
        let released =
            KeyEvent::new_with_kind(KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(cancels(&released), None);
    }

    #[test]
    fn the_listener_ends_the_turn_on_the_key_and_reads_no_further() {
        let keyboard = Keyboard::default();
        let mut keys = VecDeque::from([
            typed('y'),
            key(KeyCode::Esc, KeyModifiers::NONE),
            typed('z'),
        ]);
        let stop = hear(
            &keyboard,
            || false,
            |_| keys.pop_front().map_or(Heard::Nothing, Heard::Key),
        );
        assert_eq!(stop, Some(Stop::Escape));
        assert_eq!(keys.len(), 1, "the key after Esc was left alone");
    }

    #[test]
    fn what_is_typed_while_a_turn_runs_is_kept_for_the_next_message() {
        let keyboard = Keyboard::default();
        let stop = hear_all(
            &keyboard,
            [
                // A line end before anything was typed begins no message.
                key(KeyCode::Enter, KeyModifiers::NONE),
                typed('n'),
                typed('o'),
                typed('w'),
                key(KeyCode::Backspace, KeyModifiers::NONE),
                key(KeyCode::Char('T'), KeyModifiers::SHIFT),
                key(KeyCode::Enter, KeyModifiers::NONE),
                typed('é'),
                // Shortcuts and keys that move type nothing.
                key(KeyCode::Char('z'), KeyModifiers::CONTROL),
                key(KeyCode::Char('f'), KeyModifiers::ALT),
                key(KeyCode::Left, KeyModifiers::NONE),
                KeyEvent::new_with_kind(
                    KeyCode::Char('r'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                ),
                key(KeyCode::Enter, KeyModifiers::NONE),
                key(KeyCode::Esc, KeyModifiers::NONE),
            ],
        );
        assert_eq!(stop, Some(Stop::Escape));
        assert_eq!(keyboard.take_typed(), "noT\né");
        assert_eq!(keyboard.take_typed(), "", "it is handed over once");

        // More Backspaces than characters leave nothing, and no trouble.
        let back = key(KeyCode::Backspace, KeyModifiers::NONE);
        hear_all(&keyboard, [typed('a'), back, back, back]);
        assert_eq!(keyboard.take_typed(), "");
    }

    #[test]
    fn what_was_typed_before_a_prompt_opened_is_dropped() {
        let keyboard = Keyboard::default();
        hear_all(&keyboard, [typed('y'), typed('e'), typed('s')]);
        drop(keyboard.prompt());
        hear_all(&keyboard, [typed('o'), typed('k')]);
        assert_eq!(keyboard.take_typed(), "ok");
    }

    #[test]
    fn the_listener_stops_when_the_turn_is_over_or_the_keys_are_gone() {
        let keyboard = Keyboard::default();
        let over = AtomicBool::new(false);
        let mut asked = 0;
        let stop = hear(
            &keyboard,
            || over.load(Ordering::SeqCst),
            |_| {
                asked += 1;
                if asked == 3 {
                    over.store(true, Ordering::SeqCst);
                }
                Heard::Nothing
            },
        );
        assert_eq!(asked, 3);
        assert_eq!(stop, None);

        let mut asked = 0;
        let stop = hear(
            &keyboard,
            || false,
            |_| {
                asked += 1;
                Heard::Closed
            },
        );
        assert_eq!(asked, 1);
        assert_eq!(stop, None);
    }

    #[test]
    fn the_listener_reads_nothing_while_a_prompt_holds_the_keys() {
        let keyboard = Arc::new(Keyboard::default());
        let cancel = CancellationToken::new();
        let prompting = keyboard.prompt();
        let listener = {
            let (keyboard, cancel) = (Arc::clone(&keyboard), cancel.clone());
            thread::spawn(move || {
                let mut asked = 0;
                let stop = hear(
                    &keyboard,
                    || cancel.is_cancelled(),
                    |_| {
                        asked += 1;
                        Heard::Key(key(KeyCode::Esc, KeyModifiers::NONE))
                    },
                );
                (asked, stop)
            })
        };
        // The turn is cancelled while the prompt is open: the listener,
        // which waits for the keys, leaves without ever reading one.
        cancel.cancel();
        drop(prompting);
        assert_eq!(listener.join().expect("the listener ended"), (0, None));
    }

    #[test]
    fn a_prompt_waits_for_the_listener_to_let_go() {
        let keyboard = Arc::new(Keyboard::default());
        let listening = keyboard.listen();
        let opened = Arc::new(AtomicBool::new(false));
        let prompt = {
            let (keyboard, opened) = (Arc::clone(&keyboard), Arc::clone(&opened));
            thread::spawn(move || {
                let _keys = keyboard.prompt();
                opened.store(true, Ordering::SeqCst);
            })
        };
        // The prompt has asked for the keys once it is counted; it has
        // them only after the listener's turn at reading is over.
        while lock(&keyboard.readers).prompts == 0 {
            thread::yield_now();
        }
        assert!(!opened.load(Ordering::SeqCst));
        drop(listening);
        prompt.join().expect("the prompt opened");
        assert!(opened.load(Ordering::SeqCst));
    }
}
