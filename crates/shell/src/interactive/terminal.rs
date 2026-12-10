//! The terminal and the signals of an interactive session: what the engine
//! leaves to its host.

use std::io::IsTerminal as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;

use super::interrupt::Interrupt;

/// Keeps `COLUMNS` and `LINES` current, as bash's `checkwinsize` does. The
/// engine does not maintain them.
#[derive(Clone)]
pub(crate) struct WindowSize {
    state: Arc<WindowState>,
}

struct WindowState {
    /// Columns and rows last written to the variables, packed; zero before
    /// the first look.
    written: AtomicU32,
    resized: AtomicBool,
    created: Instant,
    /// When the terminal was last asked, in milliseconds since `created`.
    asked_at: AtomicU64,
}

impl WindowSize {
    /// The tick runs before every simple command; a loop of builtins must
    /// not pay for a look at the terminal on each turn.
    const TICK_INTERVAL: Duration = Duration::from_millis(200);

    pub(crate) fn new() -> WindowSize {
        WindowSize {
            state: Arc::new(WindowState {
                written: AtomicU32::new(0),
                resized: AtomicBool::new(false),
                created: Instant::now(),
                asked_at: AtomicU64::new(0),
            }),
        }
    }

    /// SIGWINCH arrived: the next look is not put off.
    #[cfg(unix)]
    pub(crate) fn mark_resized(&self) {
        self.state.resized.store(true, Ordering::SeqCst);
    }

    /// Passes `COLUMNS` and `LINES` to `set` when the terminal's size
    /// changed. Cheap enough to call before every command: it asks the
    /// terminal at most once per interval unless a resize was signalled.
    pub(crate) fn refresh(&self, set: impl FnMut(&str, &str)) {
        let now = u64::try_from(self.state.created.elapsed().as_millis()).unwrap_or(u64::MAX);
        let asked = self.state.asked_at.load(Ordering::Relaxed);
        let due = now.saturating_sub(asked) >= Self::TICK_INTERVAL.as_millis() as u64;
        if due || self.state.resized.load(Ordering::SeqCst) {
            self.refresh_now(set);
        }
    }

    /// Passes `COLUMNS` and `LINES` to `set` when the terminal's size
    /// changed since they were last written.
    pub(crate) fn refresh_now(&self, mut set: impl FnMut(&str, &str)) {
        let now = u64::try_from(self.state.created.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.state.asked_at.store(now, Ordering::Relaxed);
        self.state.resized.store(false, Ordering::SeqCst);
        // Without a terminal crossterm falls back to running `tput` twice.
        if !std::io::stderr().is_terminal() {
            return;
        }
        let Ok((columns, rows)) = crossterm::terminal::size() else {
            return;
        };
        let packed = (u32::from(columns) << 16) | u32::from(rows);
        if self.state.written.swap(packed, Ordering::SeqCst) != packed {
            set("COLUMNS", &columns.to_string());
            set("LINES", &rows.to_string());
        }
    }
}

/// The terminal modes the session started with. They are put back after
/// every command, so a program that dies in raw mode does not leave the next
/// prompt unusable.
#[cfg(unix)]
pub(crate) struct Modes(nix::sys::termios::Termios);

#[cfg(unix)]
impl Modes {
    pub(crate) fn capture() -> Option<Modes> {
        nix::sys::termios::tcgetattr(std::io::stdin())
            .ok()
            .map(Modes)
    }

    pub(crate) fn restore(&self) {
        use nix::sys::termios::{SetArg, tcsetattr};
        let _ = tcsetattr(std::io::stdin(), SetArg::TCSADRAIN, &self.0);
    }

    /// A line can be typed and interrupted in these modes.
    fn usable(&self) -> bool {
        use nix::sys::termios::LocalFlags;
        self.0
            .local_flags
            .contains(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ISIG)
    }
}

/// The Windows console keeps its modes per process; there is nothing to put
/// back.
#[cfg(not(unix))]
pub(crate) struct Modes;

#[cfg(not(unix))]
impl Modes {
    pub(crate) fn capture() -> Option<Modes> {
        None
    }

    pub(crate) fn restore(&self) {}

    fn usable(&self) -> bool {
        false
    }
}

pub(crate) type SavedModes = Arc<Mutex<Option<Modes>>>;

pub(crate) fn restore_modes(saved: &SavedModes) {
    if let Some(modes) = &*saved.lock().unwrap_or_else(PoisonError::into_inner) {
        modes.restore();
    }
}

/// What a line left the terminal in, after it has run.
///
/// The modes are the user's to set: `stty -ixon` at the prompt must last, as
/// in any shell. A program that died in raw mode must not cost the next
/// prompt either. So a line that succeeded and left a terminal one can type
/// at (canonical input, echo, the signal keys) is taken at its word, and
/// its modes become the ones to keep; after any other line the kept ones
/// are put back.
pub(crate) fn settle_modes(saved: &SavedModes, status: u8) {
    let mut saved = saved.lock().unwrap_or_else(PoisonError::into_inner);
    match Modes::capture() {
        Some(left) if status == 0 && left.usable() => *saved = Some(left),
        _ => {
            if let Some(modes) = &*saved {
                modes.restore();
            }
        }
    }
}

/// Gives the terminal back the way a program expects to find it: cooked
/// mode, cursor visible, bracketed paste off. For the ways out of the shell
/// that do not pass through the line editor.
pub(crate) fn release(saved: &SavedModes) {
    use std::io::Write as _;
    let _ = crossterm::terminal::disable_raw_mode();
    gpterminal_ui::term::restore();
    if let Ok(guard) = saved.try_lock()
        && let Some(modes) = &*guard
    {
        modes.restore();
    }
    let mut err = std::io::stderr();
    let _ = err.write_all(gpterminal_ui::term::LEAVE_PROMPT);
    let _ = err.flush();
}

/// A panic anywhere gives the terminal back before the message is printed.
pub(crate) fn restore_terminal_on_panic(saved: &SavedModes) {
    let saved = saved.clone();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        release(&saved);
        previous(info);
    }));
}

/// Installs the handlers an interactive shell needs. The engine installs
/// none, and the default action of each of these signals would end or stop
/// the shell. They are handlers, not `SIG_IGN`, so commands still start
/// with the default dispositions.
pub(crate) fn listen(runtime: &Handle, interrupt: &Interrupt, window: &WindowSize) {
    // SIGINT reaches the shell only while shell code, not a child, has the
    // terminal. The listener runs on another worker, so it is heard even
    // when the run never yields.
    let on_interrupt = interrupt.clone();
    runtime.spawn(async move {
        while tokio::signal::ctrl_c().await.is_ok() {
            on_interrupt.request();
        }
    });
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        // Like an interactive bash, the shell does not die of SIGTERM or
        // SIGQUIT (Ctrl-\ while shell code runs) and is not stopped by
        // Ctrl-Z.
        for kind in [
            SignalKind::quit(),
            SignalKind::terminate(),
            SignalKind::from_raw(nix::libc::SIGTSTP),
        ] {
            runtime.spawn(async move {
                if let Ok(mut stream) = signal(kind) {
                    while stream.recv().await.is_some() {}
                }
            });
        }
        let window = window.clone();
        runtime.spawn(async move {
            if let Ok(mut resized) = signal(SignalKind::window_change()) {
                while resized.recv().await.is_some() {
                    window.mark_resized();
                }
            }
        });
    }
    #[cfg(not(unix))]
    let _ = window;
}

/// Resolves when the terminal hangs up (SIGHUP). Never resolves where there
/// is no such signal.
pub(crate) async fn hangup() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut stream) = signal(SignalKind::hangup())
            && stream.recv().await.is_some()
        {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// The process group that has the terminal.
#[cfg(unix)]
pub(crate) fn foreground_group() -> Option<i32> {
    nix::unistd::tcgetpgrp(std::io::stdin())
        .ok()
        .map(nix::unistd::Pid::as_raw)
}

#[cfg(not(unix))]
pub(crate) fn foreground_group() -> Option<i32> {
    None
}

/// Passes a hangup on to what the shell leaves behind, as bash does:
/// SIGHUP, then SIGCONT so that a stopped job gets to see it. `groups` are
/// the jobs the engine keeps a process group for, `foreground` the group
/// that had the terminal, `children` every process the shell started: a
/// program started with `&` is in neither of the first two.
#[cfg(unix)]
pub(crate) fn hang_up_jobs(groups: &[i32], foreground: Option<i32>, children: &[i32]) {
    use nix::sys::signal::{Signal, kill, killpg};
    use nix::unistd::{Pid, getpgrp, getsid};

    let own = getpgrp();
    let groups = groups.iter().copied().chain(foreground).map(Pid::from_raw);
    for group in groups {
        if group != own && group.as_raw() > 1 {
            let _ = killpg(group, Signal::SIGHUP);
            let _ = killpg(group, Signal::SIGCONT);
        }
    }
    // A process id may have gone to another process since the shell's child
    // ended. One in another session is certainly not the shell's.
    let session = getsid(None).ok();
    for child in children.iter().copied().map(Pid::from_raw) {
        if child.as_raw() > 1 && session.is_some() && getsid(Some(child)).ok() == session {
            let _ = kill(child, Signal::SIGHUP);
            let _ = kill(child, Signal::SIGCONT);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn hang_up_jobs(_groups: &[i32], _foreground: Option<i32>, _children: &[i32]) {}

/// Asks processes the shell started to end.
#[cfg(unix)]
pub(crate) fn terminate(children: &[i32]) {
    use nix::sys::signal::{Signal, kill};
    for child in children {
        if *child > 1 {
            let _ = kill(nix::unistd::Pid::from_raw(*child), Signal::SIGTERM);
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn terminate(_children: &[i32]) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_written_without_a_terminal() {
        // Under `cargo test` stderr is captured; a look at the terminal
        // must then neither report a size nor start `tput`.
        if std::io::stderr().is_terminal() {
            return;
        }
        let window = WindowSize::new();
        let mut written = Vec::new();
        window.refresh_now(|name, value| written.push((name.to_owned(), value.to_owned())));
        assert!(written.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_signalled_resize_is_looked_at_once() {
        let window = WindowSize::new();
        window.refresh_now(|_, _| {});
        window.mark_resized();
        assert!(window.state.resized.load(Ordering::SeqCst));
        window.refresh(|_, _| {});
        assert!(!window.state.resized.load(Ordering::SeqCst));
    }
}
