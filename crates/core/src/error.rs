//! How a failure reaches the user.
//!
//! Library crates return `thiserror` enums. An error the user can act on says
//! how through [`Explain`]: one hint, the single most useful next step, and
//! the exit code when it is not the generic failure. The binary turns
//! whatever it ends up with into a [`Failure`] and prints it in one place:
//!
//! ```text
//! error: no API key configured for openai
//!   hint: run `gpterminal setup` or set OPENAI_API_KEY
//! ```
//!
//! Conventions for error types: messages start lower-case, carry no trailing
//! period and name the thing that failed; a message already contains the text
//! of its source when that text is what the user needs; hints are imperative
//! and name an exact command or setting; nothing in a message or hint may
//! contain a secret.

use std::error::Error;
use std::fmt;

use gpterminal_exec::ProcessError;

/// Process exit codes shared by every command.
pub mod exit {
    pub const SUCCESS: u8 = 0;
    pub const FAILURE: u8 = 1;
    /// Bad command line: unknown command, flag or argument.
    pub const USAGE: u8 = 2;
    /// Interrupted by the user (Ctrl-C).
    pub const INTERRUPTED: u8 = 130;
}

/// Implemented by error types so the binary can explain them.
pub trait Explain: Error {
    /// The one next step that would fix this, if there is one.
    fn hint(&self) -> Option<String> {
        None
    }

    fn exit_code(&self) -> u8 {
        exit::FAILURE
    }
}

/// A failure ready to be shown: message, optional hint, exit code, and the
/// underlying error for the `cause:` lines.
#[derive(Debug)]
pub struct Failure {
    message: String,
    hint: Option<String>,
    exit_code: u8,
    source: Option<Box<dyn Error + Send + Sync + 'static>>,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            hint: None,
            exit_code: exit::FAILURE,
            source: None,
        }
    }

    /// A command-line mistake (exit code 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Failure::new(message).with_exit_code(exit::USAGE)
    }

    /// The user interrupted the operation (exit code 130).
    pub fn interrupted() -> Self {
        Failure::new("interrupted").with_exit_code(exit::INTERRUPTED)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_exit_code(mut self, code: u8) -> Self {
        self.exit_code = code;
        self
    }

    pub fn with_source(
        mut self,
        source: impl Into<Box<dyn Error + Send + Sync + 'static>>,
    ) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    pub fn exit_code(&self) -> u8 {
        self.exit_code
    }

    /// At most two lines from the chain of underlying errors, skipping every
    /// link that only repeats what the message or an earlier line says.
    pub fn causes(&self) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut next: Option<&(dyn Error + 'static)> = match &self.source {
            Some(source) => Some(source.as_ref()),
            None => None,
        };
        while let Some(error) = next {
            let text = error.to_string();
            let repeats = text.is_empty()
                || self.message.contains(&text)
                || lines.iter().any(|line| line.contains(&text));
            if !repeats {
                lines.push(text);
                if lines.len() == 2 {
                    break;
                }
            }
            next = error.source();
        }
        lines
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.source {
            Some(source) => Some(source.as_ref()),
            None => None,
        }
    }
}

impl<E> From<E> for Failure
where
    E: Explain + Send + Sync + 'static,
{
    fn from(error: E) -> Self {
        Failure {
            message: error.to_string(),
            hint: error.hint(),
            exit_code: error.exit_code(),
            source: Some(Box::new(error)),
        }
    }
}

impl Explain for ProcessError {
    fn hint(&self) -> Option<String> {
        match self {
            ProcessError::NotFound { program } => {
                Some(format!("install {program} or add it to PATH"))
            }
            _ => None,
        }
    }

    fn exit_code(&self) -> u8 {
        match self {
            ProcessError::Cancelled { .. } => exit::INTERRUPTED,
            _ => exit::FAILURE,
        }
    }
}

impl Explain for crate::paths::PathsError {
    fn hint(&self) -> Option<String> {
        Some(format!(
            "set {} to the directory GPTerminal should keep its files in",
            crate::paths::CONFIG_DIR_VAR
        ))
    }
}

impl Explain for crate::usage::BudgetExceeded {}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[derive(Debug, thiserror::Error)]
    enum Sample {
        #[error("cannot read {name}: {source}")]
        Read {
            name: &'static str,
            #[source]
            source: io::Error,
        },
        #[error("upload failed")]
        Upload(#[source] Box<Sample>),
    }

    impl Explain for Sample {
        fn hint(&self) -> Option<String> {
            match self {
                Sample::Read { name, .. } => Some(format!("check that {name} exists")),
                Sample::Upload(_) => None,
            }
        }
    }

    fn missing() -> Sample {
        Sample::Read {
            name: "notes.txt",
            source: io::Error::new(io::ErrorKind::NotFound, "no such file"),
        }
    }

    #[test]
    fn an_explained_error_carries_its_hint_and_code() {
        let failure = Failure::from(missing());
        assert_eq!(failure.message(), "cannot read notes.txt: no such file");
        assert_eq!(failure.hint(), Some("check that notes.txt exists"));
        assert_eq!(failure.exit_code(), exit::FAILURE);
        assert_eq!(failure.to_string(), failure.message());
    }

    #[test]
    fn causes_skip_what_the_message_already_says() {
        // The message embeds its source, so no cause line adds anything.
        assert_eq!(Failure::from(missing()).causes(), Vec::<String>::new());

        let failure = Failure::from(Sample::Upload(Box::new(missing())));
        assert_eq!(failure.message(), "upload failed");
        assert_eq!(failure.causes(), ["cannot read notes.txt: no such file"]);
    }

    #[test]
    fn causes_stop_after_two_lines() {
        let deep = Sample::Upload(Box::new(Sample::Upload(Box::new(missing()))));
        let failure = Failure::new("sync failed").with_source(deep);
        assert_eq!(
            failure.causes(),
            ["upload failed", "cannot read notes.txt: no such file"]
        );
    }

    #[test]
    fn constructors_set_the_documented_exit_codes() {
        assert_eq!(Failure::new("x").exit_code(), 1);
        assert_eq!(Failure::usage("unknown command").exit_code(), 2);
        assert_eq!(Failure::interrupted().exit_code(), 130);
        let failure = Failure::new("x").with_hint("do y").with_exit_code(126);
        assert_eq!((failure.hint(), failure.exit_code()), (Some("do y"), 126));
    }

    #[test]
    fn process_errors_explain_themselves() {
        let failure = Failure::from(ProcessError::NotFound {
            program: "git".into(),
        });
        assert_eq!(failure.message(), "git: command not found");
        assert_eq!(failure.hint(), Some("install git or add it to PATH"));

        let cancelled = Failure::from(ProcessError::Cancelled {
            program: "git".into(),
        });
        assert_eq!(cancelled.exit_code(), exit::INTERRUPTED);
    }

    #[test]
    fn a_failure_is_itself_a_standard_error() {
        let failure = Failure::from(Sample::Upload(Box::new(missing())));
        let as_error: &dyn Error = &failure;
        assert_eq!(as_error.source().unwrap().to_string(), "upload failed");
    }
}
