//! Everything that decides whether a command may run, and everything that
//! runs one. No other crate in the workspace starts a process.
//!
//! The way from a model's command line to a process:
//!
//! 1. [`Policy::classify`] reads the line and returns a [`Verdict`].
//! 2. [`Verdict::authorize`] turns the verdict into an [`Authorized`], or
//!    refuses: always for a denied line, and for a line that needs
//!    confirmation unless there is [`Consent`].
//! 3. [`Runner::command`] takes the [`Authorized`] and runs it.
//!
//! There is no way around step 2 for text a model produced.

pub mod decision;
pub mod eval;
pub mod git;
pub mod hooks;
pub mod policy;
pub mod process;
pub mod runner;
pub mod workspace;

pub use decision::{Authorized, Consent, Decision, Dialect, Refusal, Verdict};
pub use git::{FilterError, LookingGit};
pub use hooks::{HOOK_TIMEOUT, HookContext, HookEvent, HookOutcome, HookReport, Hooks};
pub use policy::{Policy, classify};
pub use process::{
    ChildStderr, ChildStdin, ChildStdout, DEFAULT_MAX_OUTPUT, Exit, Output, OutputStream,
    PipedChild, ProcessError, Program, Stdin, Termination, find_program, kill_all,
    kill_all_on_termination,
};
pub use runner::{
    CdError, DEFAULT_TIMEOUT, Interpreter, MAX_OUTPUT_CHARS, Run, RunError, RunEvent, RunOutput,
    Runner,
};
pub use workspace::{Sensitive, Workspace, WorkspaceError, sensitive_path};
