//! The one place in the workspace that starts processes.
//!
//! [`Program`] runs a fixed argv: there is no shell between the caller and the
//! program, so nothing in an argument is ever interpreted. Shell command lines
//! go through the runner, which builds on this module after the policy has
//! classified them.
//!
//! What every captured run guarantees:
//! - a spawn failure is an error, never an exit status;
//! - output is bounded: past the cap the middle is dropped, the pipe keeps
//!   being drained so the child never blocks on it;
//! - a timeout or a cancellation stops the whole process tree, politely first
//!   where the platform has a polite way, and the wait that follows is
//!   bounded. On Unix the tree is the child's process group plus every
//!   descendant that left it; on Windows it is a job object;
//! - a process that outlives the child while holding its pipes (a background
//!   job) delays the result by a fixed grace period, not forever.
//!
//! On Unix a captured or piped child leads a session of its own. It has no
//! controlling terminal, so a program that would prompt there (`git push`
//! asking for a password, `sudo`, `ssh`) fails at once instead of waiting for
//! input that cannot reach it. Use [`Program::status`] for anything that
//! talks to the user.
//!
//! The other side of that isolation: neither a Ctrl-C typed at the terminal
//! nor the terminal closing reaches such a child. Pass the operation's
//! cancellation token to every run that can take long, and have the binary
//! await [`kill_all_on_termination`] so that nothing outlives the process.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::pending;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(unix)]
use nix::sys::signal::Signal;
#[cfg(windows)]
use process_wrap::tokio::JobObject;
#[cfg(unix)]
use process_wrap::tokio::ProcessSession;
use process_wrap::tokio::{ChildWrapper, CommandWrap};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_util::sync::CancellationToken;

pub use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

#[cfg(unix)]
mod tree;

/// Captured bytes kept per stream when [`Program::max_output`] is not called.
pub const DEFAULT_MAX_OUTPUT: usize = 8 * 1024 * 1024;

/// The longest the marker line of a capped stream can be: its fixed text and
/// the twenty digits of the largest byte count.
const MARKER_ROOM: usize = 48;

/// How long a process may take to exit after the polite stop signal before it
/// is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// How long to wait for the exit status after the kill. SIGKILL cannot be
/// refused, but a process stuck in the kernel can take arbitrarily long to go.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// How long to keep reading after the child exited while something else still
/// holds its pipes open.
const PIPE_DRAIN: Duration = Duration::from_millis(250);

/// Where the child's standard input comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stdin {
    /// The null device: the child reads end of file at once.
    Null,
    /// These bytes, then end of file.
    Bytes(Vec<u8>),
    /// The parent's standard input. A captured child has no controlling
    /// terminal and is not the terminal's foreground job: use this to pass
    /// redirected input through, and [`Program::status`] for anything that
    /// talks to the user.
    Inherit,
}

/// Which pipe a chunk of live output came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

type OutputSink = Box<dyn FnMut(OutputStream, &[u8]) + Send>;

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    /// The exit code, when the process exited on its own.
    pub code: Option<i32>,
    /// The signal that ended it (Unix only).
    pub signal: Option<i32>,
    /// The time limit ran out and the process was stopped.
    pub timed_out: bool,
}

impl Exit {
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.timed_out
    }

    /// The status a shell would report: the exit code, `128 + signal` for a
    /// signal death, 124 for a timeout (as `timeout(1)` does), and 1 when the
    /// process never reported a status.
    pub fn shell_code(&self) -> i32 {
        if self.timed_out {
            return 124;
        }
        match (self.code, self.signal) {
            (Some(code), _) => code,
            (None, Some(signal)) => 128 + signal,
            (None, None) => 1,
        }
    }

    fn from_status(status: Option<ExitStatus>, timed_out: bool) -> Self {
        #[cfg(unix)]
        let signal = status.and_then(|s| std::os::unix::process::ExitStatusExt::signal(&s));
        #[cfg(not(unix))]
        let signal = None;
        Exit {
            code: status.and_then(|s| s.code()),
            signal,
            timed_out,
        }
    }
}

/// The result of a captured run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    /// Empty when [`Program::merge_stderr`] folded it into `stdout`.
    pub stderr: Vec<u8>,
    /// A stream exceeded the cap; its middle was replaced by a one-line marker.
    pub truncated: bool,
    pub timed_out: bool,
}

impl Output {
    pub fn exit(&self) -> Exit {
        Exit {
            code: self.code,
            signal: self.signal,
            timed_out: self.timed_out,
        }
    }

    pub fn success(&self) -> bool {
        self.exit().success()
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("{program}: command not found")]
    NotFound { program: String },
    #[error("cannot run {program}: working directory {} does not exist", dir.display())]
    WorkingDir { program: String, dir: PathBuf },
    #[error("cannot run {program}: {source}")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("{program}: {source}")]
    Wait {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("{program}: cancelled")]
    Cancelled { program: String },
}

enum EnvChange {
    Set(OsString, OsString),
    Remove(OsString),
}

/// A program and its arguments, ready to run.
pub struct Program {
    program: OsString,
    args: Vec<OsString>,
    #[cfg(windows)]
    raw_args: Vec<OsString>,
    current_dir: Option<PathBuf>,
    env: Vec<EnvChange>,
    stdin: Option<Stdin>,
    timeout: Option<Duration>,
    max_output: usize,
    merge_stderr: bool,
    cancel: Option<CancellationToken>,
    on_output: Option<OutputSink>,
}

impl fmt::Debug for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Program")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("current_dir", &self.current_dir)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Program {
    /// `program` is a path, or a name looked up on `PATH`.
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Program {
            program: program.as_ref().to_os_string(),
            args: Vec::new(),
            #[cfg(windows)]
            raw_args: Vec::new(),
            current_dir: None,
            env: Vec::new(),
            stdin: None,
            timeout: None,
            max_output: DEFAULT_MAX_OUTPUT,
            merge_stderr: false,
            cancel: None,
            on_output: None,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    /// Appends text to the command line as it is, after the arguments. An
    /// argument is quoted the way the C runtime reads it back, with
    /// backslashes before embedded quotes; `cmd.exe` does not read that, so
    /// a line for it has to be passed through untouched.
    #[cfg(windows)]
    pub fn raw_arg(mut self, text: impl AsRef<OsStr>) -> Self {
        self.raw_args.push(text.as_ref().to_os_string());
        self
    }

    pub fn current_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.current_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    /// Adds or replaces one variable of the inherited environment.
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env.push(EnvChange::Set(
            key.as_ref().to_os_string(),
            value.as_ref().to_os_string(),
        ));
        self
    }

    pub fn envs<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        for (key, value) in vars {
            self = self.env(key, value);
        }
        self
    }

    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.env
            .push(EnvChange::Remove(key.as_ref().to_os_string()));
        self
    }

    /// Defaults to [`Stdin::Null`] for [`output`](Self::output) and to
    /// [`Stdin::Inherit`] for [`status`](Self::status), as in `std::process`.
    pub fn stdin(mut self, stdin: Stdin) -> Self {
        self.stdin = Some(stdin);
        self
    }

    /// Stops the process tree when the run takes longer than `limit`. The
    /// result then has `timed_out` set and holds the output captured so far.
    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
    }

    /// Caps what is kept of each stream. Past the cap the first and the last
    /// half of the budget survive, joined by a marker line that says how much
    /// was dropped; a result is therefore at most `bytes` plus that one line
    /// (under fifty bytes) long. A stream that cutting would not make shorter
    /// is kept whole.
    pub fn max_output(mut self, bytes: usize) -> Self {
        self.max_output = bytes;
        self
    }

    /// Captures stderr into `stdout` (the `2>&1` of a shell): the child
    /// gets one pipe for both, so what it writes arrives in the order it
    /// wrote it. The price is that nobody can tell the two apart any more:
    /// an [`on_output`](Self::on_output) sink sees every chunk as
    /// [`OutputStream::Stdout`].
    pub fn merge_stderr(mut self) -> Self {
        self.merge_stderr = true;
        self
    }

    /// Stops the process tree when the token is cancelled; the run then
    /// returns [`ProcessError::Cancelled`].
    pub fn cancel(mut self, token: CancellationToken) -> Self {
        self.cancel = Some(token);
        self
    }

    /// Observes captured output as it arrives, before any capping. The sink
    /// runs on the task that drives the process, so it must not block.
    pub fn on_output(mut self, sink: impl FnMut(OutputStream, &[u8]) + Send + 'static) -> Self {
        self.on_output = Some(Box::new(sink));
        self
    }

    /// Runs to completion with stdout and stderr captured.
    pub async fn output(self) -> Result<Output, ProcessError> {
        self.run(true).await
    }

    /// [`output`](Self::output) for callers without an async context. Safe to
    /// call from inside a runtime too: the process is driven on its own thread.
    pub fn output_blocking(self) -> Result<Output, ProcessError> {
        let program = self.name();
        // The runtime is built and dropped on the helper thread: neither is
        // allowed on a thread that is already inside a runtime.
        let joined = std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|source| ProcessError::Spawn { program, source })?;
                    runtime.block_on(self.output())
                })
                .join()
        });
        match joined {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Runs to completion with stdout and stderr inherited from this process.
    ///
    /// On Unix the child stays in this process's group so that it remains the
    /// terminal's foreground job (Ctrl-C reaches it, it may read the terminal).
    /// A timeout or a cancellation stops the child and its descendants one by
    /// one, found through the process table, since there is no group of their
    /// own to signal. On Windows the job object stops the tree.
    pub async fn status(self) -> Result<Exit, ProcessError> {
        self.run(false).await.map(|output| output.exit())
    }

    /// Starts a long-lived helper with all three streams piped. `stdin`,
    /// `timeout`, `max_output`, `cancel` and `on_output` do not apply: the
    /// returned child owns the process tree and stops it when dropped.
    ///
    /// The streams are driven by tokio, so this must be called from a thread
    /// inside a runtime (a blocking task counts); anywhere else it is a
    /// [`ProcessError::Spawn`].
    pub fn spawn_piped(self) -> Result<PipedChild, ProcessError> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(ProcessError::Spawn {
                program: self.name(),
                source: io::Error::other("no tokio runtime is running on this thread"),
            });
        }
        let mut running = self.spawn(Stdio::piped(), Stdio::piped(), Stdio::piped(), true)?;
        Ok(PipedChild {
            stdin: running.child.stdin().take(),
            stdout: running.child.stdout().take(),
            stderr: running.child.stderr().take(),
            running,
            exit: None,
        })
    }

    /// Turns this process into the program, as `exec` does in a shell: the
    /// program takes over the process id, the terminal and the open files.
    /// Returns only when that failed, with the reason.
    ///
    /// It is for a process that must become another one and not start it: a
    /// login shell handing its session to another shell, where whatever
    /// waits for the login shell and signals it must find that other shell.
    ///
    /// Nothing of this process outlives a success and no destructor runs, so
    /// the terminal must have been given back and everything written first.
    /// `stdin`, `timeout`, `max_output`, `cancel` and `on_output` do not
    /// apply: nothing is left to apply them. Processes this crate started
    /// are not stopped; call [`kill_all`] first where there may be any.
    ///
    /// After a failure this process is no longer what it was: its signal
    /// mask and its handling of a closed pipe were already reset for the
    /// program, and it stands in the program's working directory when one
    /// was set. Report the error and leave.
    #[cfg(unix)]
    pub fn replace_process(self) -> ProcessError {
        use std::os::unix::process::CommandExt as _;

        let mut command = std::process::Command::new(&self.program);
        self.configure(&mut command);
        self.spawn_error(command.exec())
    }

    fn name(&self) -> String {
        self.program.to_string_lossy().into_owned()
    }

    /// Gives `command` the arguments, directory and environment asked for.
    fn configure(&self, command: &mut std::process::Command) {
        command.args(&self.args);
        #[cfg(windows)]
        for raw in &self.raw_args {
            std::os::windows::process::CommandExt::raw_arg(command, raw);
        }
        if let Some(dir) = &self.current_dir {
            command.current_dir(dir);
        }
        for change in &self.env {
            match change {
                EnvChange::Set(key, value) => command.env(key, value),
                EnvChange::Remove(key) => command.env_remove(key),
            };
        }
    }

    fn executable(&self) -> OsString {
        // CreateProcess only ever appends `.exe`, while many tools on Windows
        // are `.cmd` shims (npx, yarn); the lookup applies PATHEXT.
        #[cfg(windows)]
        if Path::new(&self.program).components().count() == 1
            && let Some(found) = find_program(&self.program)
        {
            return found.into_os_string();
        }
        self.program.clone()
    }

    fn spawn(
        &self,
        stdin: Stdio,
        stdout: Stdio,
        stderr: Stdio,
        own_group: bool,
    ) -> Result<Running, ProcessError> {
        let mut command = CommandWrap::with_new(self.executable(), |command| {
            self.configure(command.as_std_mut());
            command.stdin(stdin).stdout(stdout).stderr(stderr);
        });
        // A session of its own gives the child a process group to signal and
        // takes the controlling terminal away from it: a child that merely
        // had its own group could still open the terminal, and was stopped
        // for good by the first read from it.
        #[cfg(unix)]
        if own_group {
            command.wrap(ProcessSession);
        }
        // A job object does not interfere with console input, so every child
        // gets one on Windows. It is created without kill-on-close: `Running`
        // decides when the tree dies, the same way on every platform.
        #[cfg(windows)]
        {
            let _ = own_group;
            command.wrap(JobObject);
        }
        match command.spawn() {
            #[cfg(unix)]
            Ok(child) => Ok(Running::new(child, self.name(), own_group)),
            #[cfg(windows)]
            Ok(child) => Ok(Running::new(child, self.name())),
            Err(source) => Err(self.spawn_error(source)),
        }
    }

    fn spawn_error(&self, source: io::Error) -> ProcessError {
        let program = self.name();
        // A working directory that is not there fails differently on every
        // system: like a missing program on Unix, as "the directory name is
        // invalid" on Windows. The directory itself is the reliable witness.
        if let Some(dir) = &self.current_dir
            && !dir.is_dir()
        {
            return ProcessError::WorkingDir {
                program,
                dir: dir.clone(),
            };
        }
        if source.kind() == io::ErrorKind::NotFound {
            ProcessError::NotFound { program }
        } else {
            ProcessError::Spawn { program, source }
        }
    }

    async fn run(mut self, captured: bool) -> Result<Output, ProcessError> {
        let program = self.name();
        if self.cancel.as_ref().is_some_and(|t| t.is_cancelled()) {
            return Err(ProcessError::Cancelled { program });
        }
        let output = || {
            if captured {
                Stdio::piped()
            } else {
                Stdio::inherit()
            }
        };
        let stdin = self.stdin.take().unwrap_or(if captured {
            Stdin::Null
        } else {
            Stdin::Inherit
        });
        let stdin_stdio = match &stdin {
            Stdin::Null => Stdio::null(),
            Stdin::Bytes(_) => Stdio::piped(),
            Stdin::Inherit => Stdio::inherit(),
        };
        // A child that shares the terminal must stay in its foreground
        // group: see `status`.
        let own_group = captured;
        let (mut running, merged) = if captured && self.merge_stderr {
            let pipe_error = |source| ProcessError::Spawn {
                program: program.clone(),
                source,
            };
            let (reader, for_stdout, for_stderr) = merged_pipe().map_err(pipe_error)?;
            let running = self.spawn(stdin_stdio, for_stdout, for_stderr, own_group)?;
            (running, Some(async_reader(reader).map_err(pipe_error)?))
        } else {
            let running = self.spawn(stdin_stdio, output(), output(), own_group)?;
            (running, None)
        };

        let input = match stdin {
            Stdin::Bytes(bytes) => running.child.stdin().take().map(|pipe| (pipe, bytes)),
            _ => None,
        };
        let feed = async move {
            if let Some((mut pipe, bytes)) = input {
                // A child that exits without reading everything closes the
                // pipe; that is its choice, not a failure of the run.
                let _ = pipe.write_all(&bytes).await;
                let _ = pipe.shutdown().await;
            }
        };
        tokio::pin!(feed);
        let mut fed = false;

        let mut stdout = match merged {
            Some(reader) => Some(reader),
            None => running.child.stdout().take(),
        };
        let mut stderr = running.child.stderr().take();
        let mut collector = Collector {
            stdout: Capture::new(self.max_output),
            stderr: Capture::new(self.max_output),
            sink: self.on_output.take(),
        };
        let mut out_buf = vec![0u8; 16 * 1024];
        let mut err_buf = vec![0u8; 16 * 1024];

        let deadline = self.timeout.map(|limit| Instant::now() + limit);
        let mut stop: Option<Stop> = None;
        let mut escalate_at: Option<Instant> = None;
        let mut killed = false;
        let mut status: Option<ExitStatus> = None;
        let mut drain_until: Option<Instant> = None;

        loop {
            if status.is_some() && stdout.is_none() && stderr.is_none() {
                break;
            }
            tokio::select! {
                n = read_chunk(&mut stdout, &mut out_buf), if stdout.is_some() => {
                    match n {
                        0 => stdout = None,
                        n => collector.push(OutputStream::Stdout, &out_buf[..n]),
                    }
                }
                n = read_chunk(&mut stderr, &mut err_buf), if stderr.is_some() => {
                    match n {
                        0 => stderr = None,
                        n => collector.push(OutputStream::Stderr, &err_buf[..n]),
                    }
                }
                () = &mut feed, if !fed => fed = true,
                exited = running.wait(), if status.is_none() => {
                    status = Some(exited?);
                    if stop.is_some() {
                        // The leader is gone; members of its group that ignored
                        // the polite signal must not keep running.
                        running.kill_tree();
                    }
                    drain_until = Some(Instant::now() + PIPE_DRAIN);
                }
                () = at(deadline), if stop.is_none() && status.is_none() => {
                    stop = Some(Stop::TimedOut);
                    killed = running.request_stop();
                    escalate_at = Some(Instant::now() + if killed { KILL_WAIT } else { STOP_GRACE });
                }
                () = cancelled(self.cancel.as_ref()), if stop.is_none() && status.is_none() => {
                    stop = Some(Stop::Cancelled);
                    killed = running.request_stop();
                    escalate_at = Some(Instant::now() + if killed { KILL_WAIT } else { STOP_GRACE });
                }
                () = at(escalate_at), if escalate_at.is_some() && status.is_none() => {
                    if killed {
                        // Killed and still no exit status: stop waiting. The
                        // runtime reaps the process whenever it does go.
                        break;
                    }
                    running.kill_tree();
                    killed = true;
                    escalate_at = Some(Instant::now() + KILL_WAIT);
                }
                () = at(drain_until), if drain_until.is_some() => break,
            }
        }

        if stop == Some(Stop::Cancelled) {
            return Err(ProcessError::Cancelled { program });
        }
        let exit = Exit::from_status(status, stop == Some(Stop::TimedOut));
        let (stdout, out_truncated) = collector.stdout.finish();
        let (stderr, err_truncated) = collector.stderr.finish();
        Ok(Output {
            code: exit.code,
            signal: exit.signal,
            stdout,
            stderr,
            truncated: out_truncated || err_truncated,
            timed_out: exit.timed_out,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    TimedOut,
    Cancelled,
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

async fn cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => pending().await,
    }
}

/// Returns 0 at end of file and on a read error: either way the stream is over.
async fn read_chunk<R: AsyncRead + Unpin>(pipe: &mut Option<R>, buf: &mut [u8]) -> usize {
    match pipe {
        Some(reader) => reader.read(buf).await.unwrap_or(0),
        None => pending().await,
    }
}

/// One pipe for both output streams of a child: its reading end, and the
/// writing end once for each stream. Two pipes would be read in whatever
/// order their data became ready, not in the order the child wrote it.
fn merged_pipe() -> io::Result<(io::PipeReader, Stdio, Stdio)> {
    let (reader, writer) = io::pipe()?;
    let second = writer.try_clone()?;
    Ok((reader, Stdio::from(writer), Stdio::from(second)))
}

/// Hands the reading end of a pipe to the runtime. Must run inside one.
fn async_reader(reader: io::PipeReader) -> io::Result<ChildStdout> {
    #[cfg(unix)]
    let owned = std::os::fd::OwnedFd::from(reader);
    #[cfg(windows)]
    let owned = std::os::windows::io::OwnedHandle::from(reader);
    ChildStdout::from_std(std::process::ChildStdout::from(owned))
}

struct Collector {
    stdout: Capture,
    stderr: Capture,
    sink: Option<OutputSink>,
}

impl Collector {
    fn push(&mut self, stream: OutputStream, chunk: &[u8]) {
        if let Some(sink) = &mut self.sink {
            sink(stream, chunk);
        }
        match stream {
            OutputStream::Stdout => self.stdout.push(chunk),
            OutputStream::Stderr => self.stderr.push(chunk),
        }
    }
}

/// Keeps the first and the last half of a byte budget of a stream of any
/// length. The tail buffer holds [`MARKER_ROOM`] bytes more than its half, so
/// that a stream only just over the budget can be returned whole instead of
/// being cut into something longer than itself.
struct Capture {
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl Capture {
    fn new(limit: usize) -> Self {
        let head_limit = limit / 2;
        Capture {
            head_limit,
            tail_limit: limit - head_limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let room = self.head_limit - self.head.len();
        let (first, rest) = chunk.split_at(room.min(chunk.len()));
        self.head.extend_from_slice(first);
        let tail_room = self.tail_limit + MARKER_ROOM;
        if rest.len() >= tail_room {
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - tail_room..]);
        } else {
            let overflow = (self.tail.len() + rest.len()).saturating_sub(tail_room);
            self.tail.drain(..overflow);
            self.tail.extend(rest);
        }
    }

    fn finish(mut self) -> (Vec<u8>, bool) {
        let kept = (self.head.len() + self.tail.len()) as u64;
        let tail = self.tail.make_contiguous();
        if self.total == kept {
            self.head.extend_from_slice(tail);
            return (self.head, false);
        }
        let tail = &tail[tail.len().saturating_sub(self.tail_limit)..];
        // The cut points fall anywhere; move them off the middle of a UTF-8
        // sequence so that text stays text.
        let head_len = complete_utf8_prefix(&self.head);
        let dropped_from_head = self.head.len() - head_len;
        self.head.truncate(head_len);
        let tail = skip_utf8_continuation(tail);
        let omitted = self.total - (self.head.len() + tail.len()) as u64;
        debug_assert!(omitted >= dropped_from_head as u64);
        self.head
            .extend_from_slice(format!("\n[... {omitted} bytes omitted ...]\n").as_bytes());
        self.head.extend_from_slice(tail);
        (self.head, true)
    }
}

/// Length of `bytes` without a trailing, incomplete UTF-8 sequence.
fn complete_utf8_prefix(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(4) {
        let byte = bytes[len - back];
        if byte & 0b1100_0000 == 0b1000_0000 {
            continue;
        }
        let needed = match byte {
            b if b & 0b1000_0000 == 0 => 1,
            b if b & 0b1110_0000 == 0b1100_0000 => 2,
            b if b & 0b1111_0000 == 0b1110_0000 => 3,
            b if b & 0b1111_1000 == 0b1111_0000 => 4,
            _ => return len,
        };
        return if needed > back { len - back } else { len };
    }
    len
}

fn skip_utf8_continuation(bytes: &[u8]) -> &[u8] {
    let skip = bytes
        .iter()
        .take(3)
        .take_while(|b| **b & 0b1100_0000 == 0b1000_0000)
        .count();
    &bytes[skip..]
}

/// A spawned child and its process tree.
struct Running {
    child: Box<dyn ChildWrapper>,
    program: String,
    reaped: bool,
    /// The descendants a group signal would miss, looked up when the tree
    /// has to stop.
    #[cfg(unix)]
    descendants: Option<tree::Descendants>,
    /// Keeps the tree in reach of [`kill_all`] for as long as its pid is
    /// this child's.
    live: Option<Live>,
}

impl Running {
    fn new(child: Box<dyn ChildWrapper>, program: String, #[cfg(unix)] leads_group: bool) -> Self {
        let pid = child.id();
        #[cfg(unix)]
        let live = pid.map(|pid| Live::register(pid, leads_group));
        #[cfg(windows)]
        let live = pid.map(Live::register);
        Running {
            #[cfg(unix)]
            descendants: pid.and_then(|pid| tree::Descendants::of(pid, leads_group)),
            live,
            child,
            program,
            reaped: false,
        }
    }

    /// Waits for the child itself, not for the rest of its tree.
    async fn wait(&mut self) -> Result<ExitStatus, ProcessError> {
        match self.child.inner_mut().wait().await {
            Ok(status) => {
                self.reaped = true;
                self.live = None;
                Ok(status)
            }
            Err(source) => Err(ProcessError::Wait {
                program: self.program.clone(),
                source,
            }),
        }
    }

    /// Asks the tree to stop. Returns true when that was already the kill,
    /// which is the case where the platform has no polite signal.
    fn request_stop(&mut self) -> bool {
        #[cfg(unix)]
        if self.signal_tree(Signal::SIGTERM) {
            return false;
        }
        self.kill_tree();
        true
    }

    fn kill_tree(&mut self) {
        #[cfg(unix)]
        self.signal_tree(Signal::SIGKILL);
        // Fails only when there is nothing left to kill.
        #[cfg(not(unix))]
        let _ = self.child.start_kill();
    }

    /// Signals the child (its whole group when it leads one) and then the
    /// descendants outside that group. Returns whether the child or its
    /// group could be signalled.
    #[cfg(unix)]
    fn signal_tree(&mut self, signal: Signal) -> bool {
        // Before the signal: once the child dies its descendants belong to
        // init and can no longer be told from anyone else's processes.
        if let Some(descendants) = &mut self.descendants {
            descendants.refresh(!self.reaped);
        }
        let delivered = self.child.signal(signal as i32).is_ok();
        if let Some(descendants) = &self.descendants {
            descendants.signal(signal);
        }
        delivered
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Once the leader has been reaped its group id may be reused by an
        // unrelated process, so only a tree that was never waited for is
        // killed here.
        if !self.reaped {
            self.kill_tree();
        }
    }
}

/// Every tree started here whose child has not been reaped yet.
static LIVE: Mutex<Vec<LiveEntry>> = Mutex::new(Vec::new());
static NEXT_LIVE_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
struct LiveEntry {
    id: u64,
    pid: u32,
    #[cfg(unix)]
    leads_group: bool,
}

/// Membership in [`LIVE`]; dropping it ends the membership.
#[derive(Debug)]
struct Live(u64);

fn live_trees() -> MutexGuard<'static, Vec<LiveEntry>> {
    // The list is only ever pushed to and filtered: a panic elsewhere while
    // the lock was held cannot have left it half-updated.
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Live {
    fn register(pid: u32, #[cfg(unix)] leads_group: bool) -> Live {
        let id = NEXT_LIVE_ID.fetch_add(1, Ordering::Relaxed);
        live_trees().push(LiveEntry {
            id,
            pid,
            #[cfg(unix)]
            leads_group,
        });
        Live(id)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        live_trees().retain(|entry| entry.id != self.0);
    }
}

impl LiveEntry {
    #[cfg(unix)]
    fn kill(self) {
        use nix::sys::signal::{kill, killpg};
        use nix::unistd::Pid;

        let Ok(pid) = i32::try_from(self.pid) else {
            return;
        };
        let mut descendants = tree::Descendants::of(self.pid, self.leads_group);
        if let Some(descendants) = &mut descendants {
            descendants.refresh(true);
        }
        // Either fails only for a tree that is already gone.
        let _ = if self.leads_group {
            killpg(Pid::from_raw(pid), Signal::SIGKILL)
        } else {
            kill(Pid::from_raw(pid), Signal::SIGKILL)
        };
        if let Some(descendants) = &descendants {
            descendants.signal(Signal::SIGKILL);
        }
    }

    /// The job object that holds the tree lives inside the child handle, out
    /// of reach from here. `taskkill /T` follows parent links instead.
    #[cfg(windows)]
    fn kill(self) {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &self.pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Kills every process tree that was started through this module and is
/// still running, without waiting for any of them. For the way out of the
/// process when no cancellation token will be honoured any more.
pub fn kill_all() {
    for entry in live_trees().iter() {
        entry.kill();
    }
}

/// What asked this process to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// Ctrl-C.
    Interrupt,
    /// SIGTERM on Unix, Ctrl-Break on Windows.
    Terminate,
    /// The terminal or console went away.
    Hangup,
    /// SIGQUIT, which Ctrl-\ sends from a terminal. It ends a command like
    /// SIGTERM, with status 131; Windows has no such signal.
    Quit,
}

impl Termination {
    /// The exit status a shell reports for a process ended this way.
    pub fn shell_code(self) -> i32 {
        match self {
            Termination::Hangup => 129,
            Termination::Interrupt => 130,
            Termination::Quit => 131,
            Termination::Terminate => 143,
        }
    }
}

/// Waits until this process is asked to end, kills every process tree that
/// is still running ([`kill_all`]) and says what asked.
///
/// A captured child is cut off from the terminal, so neither Ctrl-C nor a
/// closing terminal reaches it, and nothing at all reaches it when this
/// process is sent SIGTERM. The binary awaits this beside the command it
/// runs and exits when it resolves; a child started without a cancellation
/// token then still dies with its parent.
///
/// From the first poll on, these signals no longer end the process by
/// themselves: whoever awaits this is responsible for exiting.
pub async fn kill_all_on_termination() -> io::Result<Termination> {
    let termination = termination().await?;
    kill_all();
    Ok(termination)
}

#[cfg(unix)]
async fn termination() -> io::Result<Termination> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let mut quit = signal(SignalKind::quit())?;
    Ok(tokio::select! {
        _ = interrupt.recv() => Termination::Interrupt,
        _ = terminate.recv() => Termination::Terminate,
        _ = hangup.recv() => Termination::Hangup,
        _ = quit.recv() => Termination::Quit,
    })
}

#[cfg(windows)]
async fn termination() -> io::Result<Termination> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

    let mut interrupt = ctrl_c()?;
    let mut terminate = ctrl_break()?;
    let mut hangup = ctrl_close()?;
    Ok(tokio::select! {
        _ = interrupt.recv() => Termination::Interrupt,
        _ = terminate.recv() => Termination::Terminate,
        _ = hangup.recv() => Termination::Hangup,
    })
}

/// A running helper process with piped streams, such as an MCP server or an
/// audio recorder. It owns its process tree: whatever is left of the tree is
/// killed when the process has been waited for, and all of it when this is
/// dropped.
pub struct PipedChild {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
    running: Running,
    exit: Option<Exit>,
}

impl fmt::Debug for PipedChild {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipedChild")
            .field("program", &self.running.program)
            .field("id", &self.id())
            .field("exit", &self.exit)
            .finish_non_exhaustive()
    }
}

impl PipedChild {
    /// The process id, until the process has been waited for.
    pub fn id(&self) -> Option<u32> {
        self.running.child.id()
    }

    /// Waits for the process to exit on its own, then kills what it left
    /// running. Cancel-safe.
    pub async fn wait(&mut self) -> Result<Exit, ProcessError> {
        if let Some(exit) = self.exit {
            return Ok(exit);
        }
        let status = self.running.wait().await?;
        Ok(self.finished(status))
    }

    /// Stops the process tree: the polite signal first (Unix), the kill once
    /// `grace` has passed or at once where there is no polite signal. Returns
    /// how the process ended; the wait after the kill is bounded.
    pub async fn stop(&mut self, grace: Duration) -> Result<Exit, ProcessError> {
        if let Some(exit) = self.exit {
            return Ok(exit);
        }
        if !self.running.request_stop()
            && let Ok(status) = timeout(grace, self.running.wait()).await
        {
            return Ok(self.finished(status?));
        }
        self.kill_and_reap().await
    }

    /// Kills the process tree at once and waits, for a bounded time, for the
    /// exit status.
    pub async fn kill(&mut self) -> Result<Exit, ProcessError> {
        if let Some(exit) = self.exit {
            return Ok(exit);
        }
        self.kill_and_reap().await
    }

    async fn kill_and_reap(&mut self) -> Result<Exit, ProcessError> {
        self.running.kill_tree();
        match timeout(KILL_WAIT, self.running.wait()).await {
            Ok(status) => Ok(self.finished(status?)),
            Err(_) => Ok(Exit::from_status(None, false)),
        }
    }

    /// The leader is gone. Its group is killed in the same breath, while the
    /// group id cannot yet have been given to anyone else.
    fn finished(&mut self, status: ExitStatus) -> Exit {
        self.running.kill_tree();
        let exit = Exit::from_status(Some(status), false);
        self.exit = Some(exit);
        exit
    }
}

/// Finds an executable the way the operating system would: on `PATH`, with
/// the platform's executable extensions.
pub fn find_program(name: impl AsRef<OsStr>) -> Option<PathBuf> {
    which::which(name).ok()
}

#[cfg(test)]
mod tests;
