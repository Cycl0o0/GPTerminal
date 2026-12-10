//! `read` at a terminal, with Ctrl-C told to the host.
//!
//! The engine's `read` switches the terminal's interrupt key off, takes the
//! Ctrl-C byte as input and reports a read that failed: the line carries
//! on, and a loop around `read` cannot be left at all. Here the builtin is
//! given the terminal through a stream that looks at what is read, and says
//! so when Ctrl-C comes by. The reading itself stays the engine's.

use std::io::Write as _;
use std::sync::Arc;

use brush_builtins::BuiltinSet;
use brush_core::builtins::{
    Builtin, ContentOptions, ContentType, Invocation, ParseArgs, Registration, UsageError,
};
use brush_core::openfiles::{OpenFile, OpenFiles, Stream};
use brush_core::{CommandArg, ExecutionContext, ExecutionResult};

use super::{Engine, Extensions};

const NAME: &str = "read";
/// What the terminal sends for Ctrl-C while its interrupt key is off.
const CTRL_C: u8 = 0x03;

type OnInterrupt = Arc<dyn Fn() + Send + Sync>;

/// The engine's own `read`, kept to do the reading, and what to call when
/// the user interrupts it.
#[derive(Clone)]
struct Reading {
    engine_read: Registration<Extensions>,
    on_interrupt: OnInterrupt,
}

struct Read {
    args: Vec<CommandArg>,
}

impl ParseArgs for Read {
    fn content(
        name: &str,
        content_type: ContentType,
        options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        match brush_builtins::default_builtins::<Extensions>(BuiltinSet::BashMode).get(NAME) {
            Some(engine_read) => engine_read.content(name, content_type, options),
            None => Ok(String::new()),
        }
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let mut args = vec![CommandArg::String(invocation.name().to_owned())];
        args.extend(invocation.into_args());
        Ok(Read { args })
    }
}

impl Builtin<Extensions> for Read {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: ExecutionContext<'_, Extensions>,
    ) -> Result<ExecutionResult, Self::Error> {
        let Some(reading) = context.shell.builtin_state::<Reading>().cloned() else {
            return Ok(ExecutionResult::general_error());
        };
        let words: Vec<String> = self.args.iter().skip(1).map(ToString::to_string).collect();
        let options = Options::of(&words);
        let from_terminal = !options.other_descriptor
            && context
                .try_fd(OpenFiles::STDIN_FD)
                .is_some_and(|input| input.is_terminal());
        if from_terminal {
            // The engine shows a prompt only when it knows its input for a
            // terminal, which a stream is not to it.
            if let Some(prompt) = &options.prompt {
                let mut stderr = context.stderr();
                let _ = write!(stderr, "{prompt}");
                let _ = stderr.flush();
            }
            let keyboard = Keyboard {
                stdin: std::io::stdin(),
                on_interrupt: reading.on_interrupt,
            };
            context
                .params
                .set_fd(OpenFiles::STDIN_FD, OpenFile::Stream(Box::new(keyboard)));
        }
        reading.engine_read.execute(context, self.args).await
    }
}

/// What the options of a `read` say about where it reads and what it shows
/// first.
#[derive(Debug, PartialEq, Eq, Default)]
struct Options {
    /// `-p prompt`
    prompt: Option<String>,
    /// `-u fd`: the input is not standard input.
    other_descriptor: bool,
}

impl Options {
    fn of(words: &[String]) -> Options {
        /// The options that take a value, in the same word or the next.
        const WITH_VALUE: &str = "adinNptu";

        let mut options = Options::default();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            let Some(letters) = word.strip_prefix('-') else {
                break;
            };
            if letters.is_empty() || letters == "-" {
                break;
            }
            if let Some((at, letter)) = letters
                .char_indices()
                .find(|(_, letter)| WITH_VALUE.contains(*letter))
            {
                let attached = &letters[at + letter.len_utf8()..];
                let value = if attached.is_empty() {
                    words.next().map(String::as_str)
                } else {
                    Some(attached)
                };
                match letter {
                    'p' => options.prompt = value.map(str::to_owned),
                    'u' => options.other_descriptor = true,
                    _ => {}
                }
            }
        }
        options
    }
}

/// Standard input, for the engine's `read` to read a terminal through.
struct Keyboard {
    stdin: std::io::Stdin,
    on_interrupt: OnInterrupt,
}

impl std::io::Read for Keyboard {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = std::io::Read::read(&mut self.stdin, buffer)?;
        if buffer[..read].contains(&CTRL_C) {
            (self.on_interrupt)();
        }
        Ok(read)
    }
}

impl std::io::Write for Keyboard {
    fn write(&mut self, _buffer: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Stream for Keyboard {
    fn clone_box(&self) -> Box<dyn Stream> {
        Box::new(Keyboard {
            stdin: std::io::stdin(),
            on_interrupt: self.on_interrupt.clone(),
        })
    }

    #[cfg(unix)]
    fn try_clone_to_owned(&self) -> Result<std::os::fd::OwnedFd, brush_core::Error> {
        use std::os::fd::AsFd as _;
        Ok(self.stdin.as_fd().try_clone_to_owned()?)
    }

    #[cfg(unix)]
    fn try_borrow_as_fd(&self) -> Result<std::os::fd::BorrowedFd<'_>, brush_core::Error> {
        use std::os::fd::AsFd as _;
        Ok(self.stdin.as_fd())
    }
}

impl Engine {
    /// Has `read` call `on_interrupt` when the user presses Ctrl-C while it
    /// reads the terminal.
    pub(crate) fn tell_of_interrupted_reads(
        &mut self,
        on_interrupt: impl Fn() + Send + Sync + 'static,
    ) {
        let Some(engine_read) = self.shell.builtins().get(NAME).cloned() else {
            return;
        };
        self.shell.set_builtin_state(Reading {
            engine_read,
            on_interrupt: Arc::new(on_interrupt),
        });
        self.shell
            .builtins_mut()
            .register(NAME, Registration::of::<Read>());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(words: &[&str]) -> Options {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        Options::of(&words)
    }

    #[test]
    fn the_prompt_and_the_descriptor_are_found_among_the_options() {
        let prompt = |text: &str| Options {
            prompt: Some(text.to_owned()),
            other_descriptor: false,
        };
        assert_eq!(options(&["name"]), Options::default());
        assert_eq!(options(&["-r", "name"]), Options::default());
        assert_eq!(options(&["-p", "Sure? ", "answer"]), prompt("Sure? "));
        assert_eq!(options(&["-rp", "Sure? ", "answer"]), prompt("Sure? "));
        assert_eq!(options(&["-pSure?", "answer"]), prompt("Sure?"));
        assert_eq!(options(&["-n", "1", "-p", "key: "]), prompt("key: "));
        // `-p` here is the value of `-d`, and what follows `--` is a name.
        assert_eq!(options(&["-d", "-p", "name"]), Options::default());
        assert_eq!(options(&["--", "-p", "name"]), Options::default());
        assert_eq!(options(&["name", "-p", "x"]), Options::default());
        assert!(options(&["-u", "3", "line"]).other_descriptor);
        assert!(options(&["-ru3", "line"]).other_descriptor);
    }
}
