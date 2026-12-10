//! Starting the shell: its options, its startup files, the three ways it
//! runs without a line editor (`-c`, a script, commands on standard input),
//! and what a login shell does when it cannot start.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Read};
use std::path::{Path, PathBuf};

use gpterminal_core::settings::{Overrides, ThemeMode};
use gpterminal_core::{Env, Explain, Paths, ProcessEnv, Settings};
use gpterminal_ui::components::ErrorBlock;
use gpterminal_ui::{ColorChoice, Term};
use tokio::runtime::Runtime;

use crate::engine::{Engine, EngineError, Flags, NAME, Pending, Start};
use crate::interactive::interrupt::Interrupt;
use crate::interactive::terminal::{self, WindowSize};
use crate::interactive::{self, Extensions, Prepared, Session};

/// How the shell was asked to run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Options {
    /// `$0` when neither `-c` nor a script names it; `gptsh` when `None`.
    pub name: Option<String>,
    /// `-l`, `--login`, or a leading `-` in `argv[0]`.
    pub login: bool,
    /// `-i`: startup files and `$-` treat the shell as interactive even
    /// when it reads no terminal.
    pub interactive: bool,
    /// `--norc`
    pub norc: bool,
    /// `--noprofile`
    pub noprofile: bool,
    pub flags: Flags,
    pub source: Source,
}

/// Where the shell's commands come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Standard input. On a terminal this is the interactive shell;
    /// otherwise the input is run as a script. `args` are `$1` and on (`-s`).
    Stdin { args: Vec<String> },
    /// `-c text [name [args...]]`
    Command {
        text: String,
        name: Option<String>,
        args: Vec<String>,
    },
    /// `script [args...]`
    Script { path: PathBuf, args: Vec<String> },
}

impl Default for Source {
    fn default() -> Self {
        Source::Stdin { args: Vec::new() }
    }
}

/// What a `gptsh` command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    Shell(Options),
    Help,
    Version,
}

/// A command line the shell does not understand.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct UsageError {
    message: String,
}

pub(crate) const USAGE: &str = "gptsh [-lisenuvxf] [--login] [--norc] [--noprofile] [-c command [name [argument ...]] | script [argument ...]]";

impl Explain for UsageError {
    fn hint(&self) -> Option<String> {
        Some(format!("usage: {USAGE}"))
    }

    fn exit_code(&self) -> u8 {
        2
    }
}

impl Options {
    /// Reads a bash-style command line, without `argv[0]`.
    ///
    /// Single-letter options may be combined (`-lc`). With `-c` the first
    /// operand is the command text, the second `$0`, the rest `$1` and on,
    /// wherever `-c` stood among the options, as in bash.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, UsageError> {
        let mut options = Options::default();
        let mut command = false;
        let mut from_stdin = false;
        let mut args = args.into_iter().peekable();
        while let Some(arg) = args.peek() {
            // A word that is not text cannot be an option.
            let Some(arg) = arg.to_str() else { break };
            match arg {
                "--" | "-" => {
                    args.next();
                    break;
                }
                "--login" => options.login = true,
                "--norc" => options.norc = true,
                "--noprofile" => options.noprofile = true,
                "--help" => return Ok(Invocation::Help),
                "--version" => return Ok(Invocation::Version),
                _ if arg.starts_with("--") => {
                    return Err(UsageError {
                        message: format!("{arg}: invalid option"),
                    });
                }
                _ if arg.starts_with('-') => {
                    for letter in arg.chars().skip(1) {
                        match letter {
                            'c' => command = true,
                            'l' => options.login = true,
                            'i' => options.interactive = true,
                            's' => from_stdin = true,
                            'e' => options.flags.errexit = true,
                            'n' => options.flags.noexec = true,
                            'u' => options.flags.nounset = true,
                            'v' => options.flags.verbose = true,
                            'x' => options.flags.xtrace = true,
                            'f' => options.flags.noglob = true,
                            _ => {
                                return Err(UsageError {
                                    message: format!("-{letter}: invalid option"),
                                });
                            }
                        }
                    }
                }
                _ => break,
            }
            args.next();
        }

        let mut operands = args;
        let mut text = || {
            operands
                .next()
                .map(|operand| operand.to_string_lossy().into_owned())
        };
        options.source = if command {
            let Some(command) = text() else {
                return Err(UsageError {
                    message: String::from("-c: option requires an argument"),
                });
            };
            let name = text();
            Source::Command {
                text: command,
                name,
                args: std::iter::from_fn(text).collect(),
            }
        } else if from_stdin {
            Source::Stdin {
                args: std::iter::from_fn(text).collect(),
            }
        } else {
            match operands.next() {
                Some(script) => Source::Script {
                    path: PathBuf::from(script),
                    args: std::iter::from_fn(|| {
                        operands
                            .next()
                            .map(|operand| operand.to_string_lossy().into_owned())
                    })
                    .collect(),
                },
                None => Source::Stdin { args: Vec::new() },
            }
        };
        Ok(Invocation::Shell(options))
    }
}

#[derive(Debug, thiserror::Error)]
enum StartError {
    #[error("the shell's thread did not start: {0}")]
    Thread(#[source] std::io::Error),
    #[error("the async runtime did not start: {0}")]
    Runtime(#[source] std::io::Error),
    #[error("standard input cannot be shared with commands: {0}")]
    Stdin(#[source] std::io::Error),
    #[error(transparent)]
    Engine(#[from] EngineError),
}

/// A shell that is built and has read its startup files.
enum Ready {
    Command {
        engine: Engine,
        text: String,
    },
    Script {
        engine: Engine,
        path: PathBuf,
        args: Vec<String>,
    },
    Stdin {
        engine: Engine,
        input: Box<dyn Read>,
    },
    Interactive(Box<Prepared>),
}

/// The stack of every thread shell code runs on. The engine's parser and
/// interpreter recurse once per level of nesting, and a stack overflow
/// aborts the process with the terminal in whatever state it was. This is
/// several times what [`crate::engine::MAX_NESTING`] levels take; it is
/// address space, not memory, until it is used.
const STACK: usize = 64 * 1024 * 1024;

/// Runs the shell and returns its exit status.
///
/// The shell runs on a thread of its own, for the stack it needs and so
/// that it can be started from anywhere: it builds its own async runtime,
/// which the caller's thread may not do if it is already inside one.
pub(crate) fn launch(options: Options, extend: impl FnOnce(&Session) -> Extensions + Send) -> u8 {
    std::thread::scope(|scope| {
        let shell = std::thread::Builder::new()
            .name(String::from(NAME))
            .stack_size(STACK)
            .spawn_scoped(scope, || run_here(&options, extend));
        match shell {
            Ok(shell) => shell
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Err(error) => start_failed(
                &options,
                &StartError::Thread(error).to_string(),
                &ProcessEnv,
            ),
        }
    })
}

fn run_here(options: &Options, extend: impl FnOnce(&Session) -> Extensions) -> u8 {
    // As in bash: without `-c` or a script, a shell whose input and error
    // output are both terminals is interactive. The line editor draws on
    // standard error.
    let line_editor = matches!(options.source, Source::Stdin { .. })
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal();

    // Only start-up is guarded. Once commands run, handing them to another
    // shell could run them twice.
    let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        prepare(options, line_editor, extend)
    }));
    let (runtime, ready) = match prepared {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(error)) => return start_failed(options, &error.to_string(), &ProcessEnv),
        Err(panic) => return start_failed(options, panic_message(panic.as_ref()), &ProcessEnv),
    };
    let status = serve(&runtime, ready);
    // A job left running holds a blocking thread; dropping the runtime
    // would wait for it.
    runtime.shutdown_background();
    status
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("internal error")
}

fn prepare(
    options: &Options,
    line_editor: bool,
    extend: impl FnOnce(&Session) -> Extensions,
) -> Result<(Runtime, Ready), StartError> {
    // Multi-threaded in every mode: pipeline stages are tasks that do
    // blocking pipe I/O, and on one thread a full pipe would never drain.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK)
        .build()
        .map_err(StartError::Runtime)?;
    let ready = runtime.block_on(async {
        let shell_name = || options.name.clone().unwrap_or_else(|| NAME.to_owned());
        let (name, args) = match &options.source {
            Source::Stdin { args } => (shell_name(), args.clone()),
            Source::Command { name, args, .. } => {
                (name.clone().unwrap_or_else(shell_name), args.clone())
            }
            Source::Script { path, args } => (path.to_string_lossy().into_owned(), args.clone()),
        };
        let from_stdin = matches!(options.source, Source::Stdin { .. });
        let shared_stdin = if from_stdin && !line_editor {
            shared_stdin().map_err(StartError::Stdin)?
        } else {
            None
        };
        let engine_stdin = shared_stdin
            .as_ref()
            .map(std::fs::File::try_clone)
            .transpose()
            .map_err(StartError::Stdin)?;
        let interactive = options.interactive || line_editor;
        let mut engine = Engine::start(Start {
            name,
            args,
            login: options.login,
            interactive,
            job_control: line_editor,
            command_string: matches!(options.source, Source::Command { .. }),
            commands_from_stdin: from_stdin,
            flags: options.flags,
            stdin: engine_stdin,
        })
        .await?;
        let paths = Paths::resolve(&ProcessEnv).ok();

        if line_editor {
            let interrupt = Interrupt::default();
            let window = WindowSize::new();
            terminal::listen(runtime.handle(), &interrupt, &window);
            let session = Session::new(interrupt.clone());
            let mut extensions = extend(&session);
            interactive::install_tick(&mut engine, &interrupt, &window);
            extensions.register_builtins(&mut engine);
            interactive::define_own_aliases(&mut engine);
            let term = interactive_term(paths.as_ref());
            run_startup_files(&mut engine, options, paths.as_ref(), true, Some(&interrupt)).await;
            return Ok(Ready::Interactive(Box::new(Prepared {
                engine,
                term,
                interrupt,
                window,
                session,
                extensions,
            })));
        }

        run_startup_files(&mut engine, options, paths.as_ref(), interactive, None).await;
        Ok::<_, StartError>(match &options.source {
            Source::Command { text, .. } => Ready::Command {
                engine,
                text: text.clone(),
            },
            Source::Script { path, args } => Ready::Script {
                engine,
                path: path.clone(),
                args: args.clone(),
            },
            Source::Stdin { .. } => Ready::Stdin {
                engine,
                input: match shared_stdin {
                    Some(file) => Box::new(file),
                    None => Box::new(std::io::stdin()),
                },
            },
        })
    })?;
    Ok((runtime, ready))
}

/// Standard input as a descriptor of its own, for a shell that reads its
/// script from it. The shell and the commands it runs must read the same
/// unbuffered descriptor, or whoever reads first swallows what the other
/// should have got: `std::io::stdin` reads ahead by 8 KiB.
#[cfg(unix)]
fn shared_stdin() -> std::io::Result<Option<std::fs::File>> {
    use std::os::fd::AsFd as _;
    let descriptor = std::io::stdin().as_fd().try_clone_to_owned()?;
    Ok(Some(std::fs::File::from(descriptor)))
}

/// Elsewhere the script is read through the process's buffered input, which
/// builtins share and external commands do not.
#[cfg(not(unix))]
fn shared_stdin() -> std::io::Result<Option<std::fs::File>> {
    Ok(None)
}

/// The terminal handle of an interactive session. The settings are read for
/// the theme; a configuration file that cannot be read must not keep a
/// shell from starting, so the error is shown and the defaults apply.
fn interactive_term(paths: Option<&Paths>) -> Term {
    let settings = paths.map(|paths| Settings::load(paths, &ProcessEnv, &Overrides::default()));
    let theme = match &settings {
        Some(Ok(settings)) => settings.theme(),
        _ => ThemeMode::Auto,
    };
    let term = Term::detect(&ProcessEnv, ColorChoice::Auto, theme);
    if let Some(Err(error)) = settings {
        let mut block = ErrorBlock::new(error.to_string());
        if let Some(hint) = error.hint() {
            block = block.hint(hint);
        }
        let _ = term.err().show(&block);
    }
    term
}

/// Sources the startup files.
///
/// A login shell reads what bash reads (`/etc/profile`, then the first of
/// `~/.bash_profile`, `~/.bash_login`, `~/.profile`) and then
/// `<config dir>/shell/profile`. An interactive shell reads
/// `<config dir>/shell/rc`, and not `~/.bashrc` unless that file sources it.
/// A shell that is neither reads the file `BASH_ENV` names, as bash does.
/// A file that fails says so and the shell goes on. With `interrupt`
/// (a session on a terminal), Ctrl-C abandons the file being read instead
/// of killing the shell.
async fn run_startup_files(
    engine: &mut Engine,
    options: &Options,
    paths: Option<&Paths>,
    interactive: bool,
    interrupt: Option<&Interrupt>,
) {
    // An interactive shell keeps its history in its own file, whatever
    // file the shell it was started from keeps its own in. A file below
    // may name another; the history is read once they all have run. A
    // shell that keeps no history passes `HISTFILE` on as it got it.
    if interactive {
        engine.unset_var("HISTFILE");
    }

    if options.login && !options.noprofile {
        if let Some(profile) = Engine::system_profile()
            && profile.is_file()
        {
            // On macOS `/etc/profile` leads to `/etc/bashrc_Apple_Terminal`,
            // which under Terminal.app moves `HISTFILE` to a file per
            // window and merges the files with `history` options the
            // engine lacks. Its own switch turns that off; the shell's
            // history file is shared between windows already.
            #[cfg(target_os = "macos")]
            if engine.var("SHELL_SESSION_HISTORY").is_none() {
                engine.set_var("SHELL_SESSION_HISTORY", "0");
            }
            let outcome = guarded(interrupt, engine.source_file(profile)).await;
            report(engine, outcome);
            engine.take_stock_of_the_prompt();
        }
        let home = engine.var("HOME").map(PathBuf::from);
        let own = paths.map(Paths::shell_profile_file);
        let bash = home.and_then(|home| {
            [".bash_profile", ".bash_login", ".profile"]
                .into_iter()
                .map(|name| home.join(name))
                .find(|file| file.is_file())
        });
        for profile in bash.into_iter().chain(own.filter(|file| file.is_file())) {
            let outcome = guarded(interrupt, engine.source_file(&profile)).await;
            report(engine, outcome);
        }
    }
    if !interactive {
        if !options.login
            && let Some(file) = engine.var("BASH_ENV")
            && Path::new(&file).is_file()
        {
            let outcome = engine.source_file(Path::new(&file)).await;
            report(engine, Some(outcome));
        }
        return;
    }

    if engine.var("HISTFILE").is_none()
        && let Some(history) = paths.and_then(private_history_file)
    {
        engine.set_var("HISTFILE", &history);
    }
    if !options.norc
        && let Some(rc) = paths.map(Paths::shell_rc_file)
        && rc.is_file()
    {
        let outcome = guarded(interrupt, engine.source_file(&rc)).await;
        report(engine, outcome);
    }
    let history = engine.load_history().await;
    report(engine, Some(history));
}

/// The shell's own history file. It is created here, readable by its owner
/// only: typed lines can hold passwords and tokens. The engine appends to
/// the file and keeps its mode.
fn private_history_file(paths: &Paths) -> Option<String> {
    use gpterminal_core::fsutil::{Access, create_private_dir, write_atomic};

    let file = paths.shell_history_file();
    if !file.exists() {
        create_private_dir(&paths.shell_dir()).ok()?;
        write_atomic(&file, b"", Access::Private).ok()?;
    }
    file.to_str().map(str::to_owned)
}

async fn guarded<T>(interrupt: Option<&Interrupt>, work: impl Future<Output = T>) -> Option<T> {
    match interrupt {
        Some(interrupt) => {
            interrupt.begin();
            interrupt.guard(work).await
        }
        None => Some(work.await),
    }
}

fn report(engine: &Engine, outcome: Option<Result<(), EngineError>>) {
    if let Some(Err(error)) = outcome {
        engine.report(&error);
    }
}

fn serve(runtime: &Runtime, ready: Ready) -> u8 {
    match ready {
        Ready::Command { mut engine, text } => runtime.block_on(async {
            let status = match engine.run_command_string(text).await {
                Ok(outcome) => outcome.status,
                Err(error) => {
                    engine.report(&error);
                    1
                }
            };
            engine.settle_jobs().await;
            status
        }),
        Ready::Script {
            mut engine,
            path,
            args,
        } => runtime.block_on(async {
            let status = match engine.run_script(&path, args).await {
                Ok(outcome) => outcome.status,
                Err(error) => {
                    engine.report(&error);
                    script_failure_status(&path)
                }
            };
            engine.settle_jobs().await;
            status
        }),
        Ready::Stdin { engine, input } => runtime.block_on(read_commands(engine, input)),
        Ready::Interactive(prepared) => interactive::run(runtime.handle(), *prepared),
    }
}

/// As in bash: 127 for a script that is not there, 126 for one that cannot
/// be run.
fn script_failure_status(path: &Path) -> u8 {
    if path.exists() { 126 } else { 127 }
}

/// Runs the commands on standard input, one complete program at a time.
async fn read_commands(mut engine: Engine, mut input: Box<dyn Read>) -> u8 {
    let mut status = 0;
    while let Some(program) = read_program(&engine, input.as_mut()) {
        match engine.run(program, NAME).await {
            Ok(outcome) => {
                status = outcome.status;
                if outcome.exit {
                    break;
                }
            }
            Err(error) => {
                engine.report(&error);
                status = 1;
            }
        }
    }
    engine.set_last_status(status);
    engine.run_exit_trap().await;
    let status = engine.last_status();
    engine.settle_jobs().await;
    status
}

/// Reads lines until they form a complete program; `None` at end of input.
fn read_program(engine: &Engine, input: &mut dyn Read) -> Option<String> {
    let mut pending = Pending::default();
    while let Some(line) = read_line(input) {
        if let Some(program) = pending.push(&line, engine) {
            return Some(program);
        }
    }
    (!pending.is_empty()).then(|| pending.take())
}

/// One line, read a byte at a time so that nothing after it is taken from
/// the commands the line runs.
fn read_line(input: &mut dyn Read) -> Option<String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                bytes.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// The shell could not be built. An ordinary shell says so and fails. A
/// login shell that only failed would lock its user out of the account, so
/// it hands over to another shell.
fn start_failed(options: &Options, reason: &str, env: &dyn Env) -> u8 {
    let term = Term::detect(env, ColorChoice::Auto, ThemeMode::Auto);
    hand_over(options, reason, env, &term)
}

fn hand_over(options: &Options, reason: &str, env: &dyn Env, term: &Term) -> u8 {
    if !options.login {
        let _ = term.err().line(format!("{NAME}: cannot start: {reason}"));
        return 1;
    }
    let shell = fallback_shell(env);
    let _ = term.err().line(format!(
        "{NAME}: cannot start ({reason}); running {} instead",
        shell.display()
    ));
    run_fallback(&shell, &fallback_arguments(options)).unwrap_or_else(|error| {
        let _ = term.err().line(format!("{NAME}: {error}"));
        1
    })
}

/// The key of `<config dir>/shell/state.json` under which `shell install`
/// records the login shell it replaced.
pub const PREVIOUS_SHELL_KEY: &str = "previous_shell";

/// The shell to hand over to: the login shell recorded at install time, or
/// `/bin/sh`.
fn fallback_shell(env: &dyn Env) -> PathBuf {
    let recorded = || {
        let paths = Paths::resolve(env).ok()?;
        let state = std::fs::read_to_string(paths.shell_state_file()).ok()?;
        let state: serde_json::Value = serde_json::from_str(&state).ok()?;
        let shell = PathBuf::from(state.get(PREVIOUS_SHELL_KEY)?.as_str()?);
        // A record that names this shell would hand over to itself forever.
        let own = shell.file_name().is_some_and(|name| name == NAME);
        (shell.is_absolute() && shell.is_file() && !own).then_some(shell)
    };
    recorded().unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

/// What the other shell is asked to do: the same work, as a login shell.
fn fallback_arguments(options: &Options) -> Vec<OsString> {
    let mut arguments = vec![OsString::from("-l")];
    match &options.source {
        Source::Stdin { .. } => {}
        Source::Command { text, name, args } => {
            arguments.push("-c".into());
            arguments.push(text.into());
            arguments.extend(name.iter().map(OsString::from));
            arguments.extend(args.iter().map(OsString::from));
        }
        Source::Script { path, args } => {
            arguments.push(path.into());
            arguments.extend(args.iter().map(OsString::from));
        }
    }
    arguments
}

/// Hands the session to the other shell by becoming it, and returns only
/// when that failed. Whatever started this login shell (`login`, `sshd`, a
/// terminal) waits for this process and signals it; as a child, the other
/// shell would be neither.
#[cfg(unix)]
fn run_fallback(shell: &Path, arguments: &[OsString]) -> Result<u8, String> {
    let error = gpterminal_exec::Program::new(shell)
        .args(arguments)
        .replace_process();
    Err(error.to_string())
}

/// Windows cannot replace a process: the other shell runs as a child, and
/// its status is this shell's.
#[cfg(not(unix))]
fn run_fallback(shell: &Path, arguments: &[OsString]) -> Result<u8, String> {
    use gpterminal_exec::process::{Program, Stdin};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let exit = runtime
        .block_on(
            Program::new(shell)
                .args(arguments)
                .stdin(Stdin::Inherit)
                .status(),
        )
        .map_err(|error| error.to_string())?;
    Ok(u8::try_from(exit.shell_code()).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use gpterminal_core::MapEnv;
    use gpterminal_ui::Capture;

    use super::*;

    fn parse(args: &[&str]) -> Result<Invocation, UsageError> {
        Options::parse(args.iter().map(OsString::from))
    }

    fn shell(args: &[&str]) -> Options {
        match parse(args) {
            Ok(Invocation::Shell(options)) => options,
            other => panic!("{args:?} gave {other:?}"),
        }
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn no_arguments_read_standard_input() {
        assert_eq!(shell(&[]), Options::default());
        assert_eq!(Options::default().source, Source::Stdin { args: vec![] });
    }

    #[test]
    fn a_command_string_takes_its_name_and_arguments() {
        let options = shell(&["-c", "echo $0 $1", "name", "one", "two"]);
        assert_eq!(
            options.source,
            Source::Command {
                text: String::from("echo $0 $1"),
                name: Some(String::from("name")),
                args: strings(&["one", "two"]),
            }
        );
        assert!(!options.login);

        assert_eq!(
            shell(&["-c", "true"]).source,
            Source::Command {
                text: String::from("true"),
                name: None,
                args: vec![],
            }
        );
    }

    #[test]
    fn single_letters_combine_and_c_takes_the_first_operand() {
        let options = shell(&["-ilc", "env"]);
        assert!(options.login && options.interactive);
        assert_eq!(
            options.source,
            Source::Command {
                text: String::from("env"),
                name: None,
                args: vec![],
            }
        );

        // As in bash, options may follow `-c`; the command is the first
        // word that is not one.
        let options = shell(&["-c", "-l", "echo hi"]);
        assert!(options.login);
        assert!(matches!(options.source, Source::Command { ref text, .. } if text == "echo hi"));
    }

    #[test]
    fn long_options_and_set_flags_are_read() {
        let options = shell(&["--login", "--norc", "--noprofile", "-eux", "-fnv"]);
        assert!(options.login && options.norc && options.noprofile);
        assert_eq!(
            options.flags,
            Flags {
                errexit: true,
                nounset: true,
                xtrace: true,
                verbose: true,
                noglob: true,
                noexec: true,
            }
        );
    }

    #[test]
    fn the_first_operand_is_a_script_and_ends_the_options() {
        let options = shell(&["-e", "build.sh", "-l", "--norc"]);
        assert!(!options.login && !options.norc);
        assert_eq!(
            options.source,
            Source::Script {
                path: PathBuf::from("build.sh"),
                args: strings(&["-l", "--norc"]),
            }
        );
    }

    #[test]
    fn s_reads_standard_input_with_positional_parameters() {
        assert_eq!(
            shell(&["-s", "a", "b"]).source,
            Source::Stdin {
                args: strings(&["a", "b"])
            }
        );
    }

    #[test]
    fn a_double_dash_ends_the_options() {
        assert_eq!(
            shell(&["--", "-odd-name.sh"]).source,
            Source::Script {
                path: PathBuf::from("-odd-name.sh"),
                args: vec![],
            }
        );
    }

    #[test]
    fn help_and_version_are_requests_of_their_own() {
        assert_eq!(parse(&["--version"]), Ok(Invocation::Version));
        assert_eq!(parse(&["-l", "--help"]), Ok(Invocation::Help));
    }

    #[test]
    fn unknown_options_and_a_missing_command_are_usage_errors() {
        for (args, message) in [
            (&["-z"][..], "-z: invalid option"),
            (&["-lq"][..], "-q: invalid option"),
            (&["--rcfile"][..], "--rcfile: invalid option"),
            (&["-c"][..], "-c: option requires an argument"),
        ] {
            let error = parse(args).expect_err("usage error");
            assert_eq!(error.to_string(), message);
            assert_eq!(error.exit_code(), 2);
            assert!(
                error
                    .hint()
                    .is_some_and(|hint| hint.starts_with("usage: gptsh"))
            );
        }
    }

    #[test]
    fn a_script_that_is_missing_fails_with_127_and_an_unusable_one_with_126() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(script_failure_status(&dir.path().join("absent.sh")), 127);
        assert_eq!(script_failure_status(dir.path()), 126);
    }

    #[test]
    fn lines_are_read_one_at_a_time() {
        let mut input: &[u8] = b"echo one\necho two";
        assert_eq!(read_line(&mut input).as_deref(), Some("echo one\n"));
        assert_eq!(input, b"echo two");
        assert_eq!(read_line(&mut input).as_deref(), Some("echo two"));
        assert_eq!(read_line(&mut input), None);
    }

    fn env_with_state(dir: &Path, state: Option<&str>) -> MapEnv {
        if let Some(state) = state {
            let paths = Paths::at(dir);
            std::fs::create_dir_all(paths.shell_dir()).expect("create");
            std::fs::write(paths.shell_state_file(), state).expect("write");
        }
        MapEnv::new().with(
            gpterminal_core::paths::CONFIG_DIR_VAR,
            dir.to_string_lossy(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_fallback_is_the_recorded_shell_when_it_exists() {
        let dir = tempfile::tempdir().expect("temp dir");
        let shell = dir.path().join("oldsh");
        std::fs::write(&shell, "#!/bin/sh\n").expect("write");
        let state = format!(r#"{{"previous_shell": {:?}}}"#, shell.to_string_lossy());
        let env = env_with_state(dir.path(), Some(&state));
        assert_eq!(fallback_shell(&env), shell);
    }

    #[test]
    fn the_fallback_is_bin_sh_without_a_usable_record() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            fallback_shell(&env_with_state(dir.path(), None)),
            PathBuf::from("/bin/sh")
        );

        let own = dir.path().join(NAME);
        std::fs::write(&own, "").expect("write");
        for state in [
            String::from("not json"),
            String::from(r#"{"previous_shell": 7}"#),
            String::from(r#"{"previous_shell": "relative/zsh"}"#),
            String::from(r#"{"previous_shell": "/nonexistent/shell"}"#),
            format!(r#"{{"previous_shell": {:?}}}"#, own.to_string_lossy()),
        ] {
            let dir = tempfile::tempdir().expect("temp dir");
            let env = env_with_state(dir.path(), Some(&state));
            assert_eq!(fallback_shell(&env), PathBuf::from("/bin/sh"), "{state}");
        }
    }

    #[test]
    fn the_fallback_is_asked_to_do_the_same_work() {
        let login = |source| Options {
            login: true,
            source,
            ..Options::default()
        };
        assert_eq!(
            fallback_arguments(&login(Source::Stdin { args: vec![] })),
            ["-l"]
        );
        assert_eq!(
            fallback_arguments(&login(Source::Command {
                text: String::from("echo hi"),
                name: Some(String::from("name")),
                args: strings(&["a"]),
            })),
            ["-l", "-c", "echo hi", "name", "a"]
        );
        assert_eq!(
            fallback_arguments(&login(Source::Script {
                path: PathBuf::from("/tmp/s.sh"),
                args: strings(&["x"]),
            })),
            ["-l", "/tmp/s.sh", "x"]
        );
    }

    #[test]
    fn a_shell_that_is_not_a_login_shell_just_fails() {
        let dir = tempfile::tempdir().expect("temp dir");
        let env = env_with_state(dir.path(), None);
        let capture = Capture::plain();
        assert_eq!(
            hand_over(&Options::default(), "engine error", &env, capture.term()),
            1
        );
        assert_eq!(capture.err(), "gptsh: cannot start: engine error\n");
    }

    #[tokio::test]
    async fn the_shell_can_be_started_from_inside_a_runtime() {
        let options = Options {
            source: Source::Command {
                text: String::from("exit 7"),
                name: None,
                args: vec![],
            },
            ..Options::default()
        };
        assert_eq!(launch(options, |_| Extensions::default()), 7);
    }

    #[test]
    fn a_panic_is_described_by_its_message() {
        let text: Box<dyn std::any::Any + Send> = Box::new("static message");
        assert_eq!(panic_message(text.as_ref()), "static message");
        let owned: Box<dyn std::any::Any + Send> = Box::new(String::from("owned message"));
        assert_eq!(panic_message(owned.as_ref()), "owned message");
        let other: Box<dyn std::any::Any + Send> = Box::new(7_u8);
        assert_eq!(panic_message(other.as_ref()), "internal error");
    }
}
