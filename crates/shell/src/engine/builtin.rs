//! Builtins the host program adds to the engine's own.
//!
//! A host builtin is found like any other: `type`, `help`, `compgen -b` and
//! `enable` know it, a function of the same name shadows it, and it reads
//! and writes through the pipes and redirections of its invocation.

use std::marker::PhantomData;
use std::path::Path;

use brush_core::builtins::{
    Builtin, ContentOptions, ContentType, Invocation, ParseArgs, Registration, UsageError,
};
use brush_core::openfiles::OpenFiles;
use brush_core::{ExecutionContext, ExecutionResult, SourceInfo};

use super::{Engine, Extensions, NAME, set_var};

/// A builtin implemented outside the engine.
pub trait HostBuiltin: Send + Sync + 'static {
    /// The word that runs it.
    const NAME: &'static str;
    /// Its arguments as `help` shows them after the name; empty when it
    /// takes none.
    const SYNOPSIS: &'static str;
    /// One line saying what it does.
    const SUMMARY: &'static str;
    /// What the host shares with the builtin. The engine clones it into
    /// every subshell, so anything mutable in it sits behind an `Arc`.
    type State: Clone + Send + Sync + 'static;

    /// Runs one invocation and returns its exit status. The future is
    /// dropped when the user interrupts the line.
    fn run(state: Self::State, call: BuiltinCall<'_>) -> impl Future<Output = u8> + Send;
}

/// One invocation of a host builtin.
pub struct BuiltinCall<'a> {
    context: ExecutionContext<'a, Extensions>,
    args: Vec<String>,
}

impl BuiltinCall<'_> {
    /// The words after the builtin's name, expanded.
    pub fn args(&self) -> &[String] {
        &self.args
    }

    /// Standard input of this invocation: a pipe or a redirection when
    /// there is one.
    pub fn stdin(&self) -> impl std::io::Read + 'static {
        self.context.stdin()
    }

    pub fn stdout(&self) -> impl std::io::Write + 'static {
        self.context.stdout()
    }

    pub fn stderr(&self) -> impl std::io::Write + 'static {
        self.context.stderr()
    }

    /// The shell's working directory, which is not the process's.
    pub fn working_dir(&self) -> &Path {
        self.context.shell.working_dir()
    }

    /// `$?` as the command before this one left it.
    pub fn last_status(&self) -> u8 {
        self.context.shell.last_exit_status()
    }

    /// Sets a global variable in the calling shell, keeping its attributes.
    pub fn set_var(&mut self, name: &str, value: &str) {
        set_var(self.context.shell, name, value);
    }

    /// `PIPESTATUS` as the command before this one left it.
    pub(crate) fn pipeline_statuses(&self) -> &[u8] {
        self.context.shell.last_pipeline_statuses()
    }

    /// The invocation runs in a copy of the shell: a pipeline stage,
    /// `( )`, `$( )` or a `&` job.
    pub(crate) fn in_subshell(&self) -> bool {
        self.context.shell.is_subshell()
    }

    /// Whether the shell this runs in makes itself the terminal's
    /// foreground group after every command it has waited for. The engine
    /// switches that off in the copy that runs a `&` job.
    pub(crate) fn reclaims_terminal(&self) -> bool {
        self.context.shell.options().interactive
    }

    /// Whether standard input of this invocation is a terminal.
    pub(crate) fn stdin_is_terminal(&self) -> bool {
        self.context
            .try_fd(OpenFiles::STDIN_FD)
            .is_some_and(|file| file.is_terminal())
    }

    /// Whether standard output of this invocation is a terminal: not a
    /// pipe, a file or `$( )`, whatever redirection made it so.
    pub(crate) fn stdout_is_terminal(&self) -> bool {
        self.context
            .try_fd(OpenFiles::STDOUT_FD)
            .is_some_and(|file| file.is_terminal())
    }

    pub(crate) fn stop_reclaiming_terminal(&mut self) {
        self.context.shell.options_mut().interactive = false;
    }

    /// Replaces the state of the builtin `B` in the shell this invocation
    /// runs in, and in the copies made of it from now on.
    pub(crate) fn set_state<B: HostBuiltin>(&mut self, state: B::State) {
        self.context.shell.set_builtin_state(Slot::<B>(state));
    }

    /// Runs shell code in the calling shell. It sees `$?` as the builtin
    /// found it.
    pub(crate) async fn run(&mut self, text: &str) {
        let _ = self
            .context
            .shell
            .run_string(text, &SourceInfo::from(NAME), &self.context.params)
            .await;
    }
}

struct Slot<B: HostBuiltin>(B::State);

impl<B: HostBuiltin> Clone for Slot<B> {
    fn clone(&self) -> Self {
        Slot(self.0.clone())
    }
}

struct Adapter<B> {
    args: Vec<String>,
    builtin: PhantomData<fn() -> B>,
}

fn usage<B: HostBuiltin>(name: &str) -> String {
    if B::SYNOPSIS.is_empty() {
        format!("{name}: {name}")
    } else {
        format!("{name}: {name} {}", B::SYNOPSIS)
    }
}

impl<B: HostBuiltin> ParseArgs for Adapter<B> {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{}\n", usage::<B>(name)),
            ContentType::ShortDescription => format!("{name} - {}\n", B::SUMMARY),
            ContentType::DetailedHelp | ContentType::ManPage => {
                format!("{}\n    {}\n", usage::<B>(name), B::SUMMARY)
            }
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let name = invocation.name().to_owned();
        let args: Vec<String> = invocation
            .into_args()
            .into_iter()
            .map(String::from)
            .collect();
        if args.len() == 1 && args[0] == "--help" {
            return Err(UsageError::help(format!(
                "{}\n    {}",
                usage::<B>(&name),
                B::SUMMARY
            )));
        }
        Ok(Adapter {
            args,
            builtin: PhantomData,
        })
    }
}

impl<B: HostBuiltin> Builtin<Extensions> for Adapter<B> {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: ExecutionContext<'_, Extensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(slot) = context.shell.builtin_state::<Slot<B>>().cloned() else {
            return Ok(ExecutionResult::general_error());
        };
        let call = BuiltinCall {
            context,
            args: self.args,
        };
        Ok(ExecutionResult::new(B::run(slot.0, call).await))
    }
}

impl Engine {
    /// Adds a builtin, replacing any registered under its name.
    pub(crate) fn register<B: HostBuiltin>(&mut self, state: B::State) {
        self.shell.set_builtin_state(Slot::<B>(state));
        self.shell
            .builtins_mut()
            .register(B::NAME, Registration::of::<Adapter<B>>());
    }
}
