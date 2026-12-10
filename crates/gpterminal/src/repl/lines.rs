//! Where the REPL's lines come from: the line editor on a terminal that can
//! redraw, or standard input read one line at a time otherwise.

use std::io::BufRead;
use std::path::Path;

use async_trait::async_trait;
use gpterminal_ui::Term;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::history::InputHistory;
use crate::interrupt::Interrupts;

/// What one read came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Read {
    /// A message or a slash command, line ends inside it kept.
    Line(String),
    /// Ctrl-C at an empty prompt; in a terminal's line mode, Ctrl-C at the
    /// prompt, which drops what was typed.
    Interrupted,
    /// Ctrl-D at an empty prompt, the end of the input, or the command
    /// told to stop.
    End,
}

#[async_trait]
pub(crate) trait Lines: Send {
    /// The next line. `typed` is what was typed while the last turn ran:
    /// the editor starts the line with it, and it is never sent by itself.
    async fn next(&mut self, typed: String) -> Read;
}

/// Lines read as they come, without an editor: from an input that is no
/// terminal, as 3.x's code prompt read them, and from a terminal that
/// cannot redraw, in its own line mode. One message a line, a line ending
/// in `\` going on in the next one, the carriage return of a CRLF line end
/// dropped.
pub(crate) struct Piped {
    asks: std::sync::mpsc::Sender<()>,
    physical: mpsc::UnboundedReceiver<String>,
    /// A line was asked for and has not come. A read that Ctrl-C ended
    /// leaves it asked for, and the line typed next answers it: a second
    /// request would have the reader take the line after that during the
    /// next turn, from under its approval prompts.
    awaited: bool,
    stop: CancellationToken,
    typed_at: Option<TypedAt>,
}

/// A terminal that is typed at but cannot redraw.
struct TypedAt {
    term: Term,
    prompt: String,
    interrupts: Interrupts,
    history: InputHistory,
}

impl Piped {
    /// Reads `input` on a thread of its own, a line when one is asked for:
    /// nothing is read while a turn runs, so an approval prompt that reads
    /// the same terminal gets its answer. A read from a pipe nobody writes
    /// to cannot be given up, and must not hold a thread the runtime waits
    /// for; the thread ends at the end of the input, or with the process.
    pub(crate) fn new(input: impl BufRead + Send + 'static, stop: CancellationToken) -> Piped {
        let (asks, asked) = std::sync::mpsc::channel::<()>();
        let (lines, physical) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let mut input = input;
            for () in asked {
                let mut bytes = Vec::new();
                match input.read_until(b'\n', &mut bytes) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&bytes);
                        let line = line.strip_suffix('\n').unwrap_or(&line);
                        let line = line.strip_suffix('\r').unwrap_or(line);
                        if lines.send(line.to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Piped {
            asks,
            physical,
            awaited: false,
            stop,
            typed_at: None,
        }
    }

    /// For a terminal that is typed at but cannot redraw: writes `prompt`
    /// on `term`'s stderr before each line is read, keeps the lines in the
    /// input history at `history`, as the editor does, and lets Ctrl-C
    /// clear the line, where it would otherwise stop the command.
    pub(crate) fn prompting(
        mut self,
        term: &Term,
        prompt: String,
        interrupts: &Interrupts,
        history: &Path,
    ) -> Piped {
        self.typed_at = Some(TypedAt {
            term: term.clone(),
            prompt,
            interrupts: interrupts.clone(),
            history: InputHistory::load(history),
        });
        self
    }
}

/// How the wait for one physical line ended.
enum Waited {
    Line(Option<String>),
    Stopped,
    Interrupted,
}

#[async_trait]
impl Lines for Piped {
    /// What was typed while a turn ran was read by nobody here: `typed` is
    /// empty, or keys of a terminal the input is not, and is dropped.
    async fn next(&mut self, _typed: String) -> Read {
        // In the terminal's line mode Ctrl-C is a signal, and the terminal
        // drops the line typed so far: within this scope the first one ends
        // the read, as Ctrl-C clears the editor's line, and does not stop
        // the command.
        let scope = self
            .typed_at
            .as_ref()
            .map(|typed_at| typed_at.interrupts.scope());
        let mut text = String::new();
        loop {
            if let Some(typed_at) = &self.typed_at {
                let shown = if text.is_empty() {
                    typed_at.prompt.as_str()
                } else {
                    "  "
                };
                // A prompt that cannot be written changes nothing about
                // what is read.
                let _ = typed_at.term.err().fragment(shown);
            }
            if !self.awaited {
                if self.asks.send(()).is_err() {
                    return if text.is_empty() {
                        Read::End
                    } else {
                        Read::Line(text)
                    };
                }
                self.awaited = true;
            }
            let interrupted = async {
                match &scope {
                    Some(scope) => scope.token().cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let waited = tokio::select! {
                // The scope ends with the command too, which is no Ctrl-C.
                biased;
                () = self.stop.cancelled() => Waited::Stopped,
                () = interrupted => Waited::Interrupted,
                line = self.physical.recv() => Waited::Line(line),
            };
            let physical = match waited {
                Waited::Line(line) => line,
                Waited::Stopped => return Read::End,
                Waited::Interrupted => {
                    if let Some(typed_at) = &self.typed_at {
                        // After the `^C` the terminal echoed.
                        let _ = typed_at.term.err().blank();
                    }
                    return Read::Interrupted;
                }
            };
            self.awaited = false;
            let Some(line) = physical else {
                // A continued line the input ended in is still a message.
                return if text.is_empty() {
                    Read::End
                } else {
                    Read::Line(text)
                };
            };
            match line.strip_suffix('\\') {
                Some(start) => {
                    text.push_str(start);
                    text.push('\n');
                }
                None => {
                    text.push_str(&line);
                    if let Some(typed_at) = &mut self.typed_at {
                        typed_at.history.remember(&text, &typed_at.term);
                    }
                    return Read::Line(text);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future as _;
    use std::io::{Cursor, Write as _};
    use std::task::{Context, Waker};

    use gpterminal_exec::Termination;

    use super::*;
    use crate::interrupt::Delivery;

    async fn all(input: &str) -> Vec<Read> {
        let mut lines = Piped::new(Cursor::new(input.to_owned()), CancellationToken::new());
        let mut read = Vec::new();
        loop {
            let next = lines.next(String::new()).await;
            let end = next == Read::End;
            read.push(next);
            if end {
                return read;
            }
        }
    }

    fn line(text: &str) -> Read {
        Read::Line(text.to_owned())
    }

    #[tokio::test]
    async fn each_line_is_a_message_and_a_backslash_continues_it() {
        assert_eq!(
            all("plain one\nplain two\r\nfirst \\\nsecond\n\nlast").await,
            [
                line("plain one"),
                line("plain two"),
                line("first \nsecond"),
                line(""),
                line("last"),
                Read::End
            ]
        );
    }

    #[tokio::test]
    async fn a_terminal_without_an_editor_is_prompted_for_each_line_and_keeps_them() {
        let capture = gpterminal_ui::Capture::plain();
        let dir = tempfile::tempdir().expect("tempdir");
        let history = dir.path().join("history_chat");
        let mut lines = Piped::new(
            Cursor::new("one \\\ntwo\nthree\n".to_owned()),
            CancellationToken::new(),
        )
        .prompting(
            capture.term(),
            "chat > ".to_owned(),
            &Interrupts::new(),
            &history,
        );
        assert_eq!(lines.next(String::new()).await, line("one \ntwo"));
        assert_eq!(lines.next(String::new()).await, line("three"));
        assert_eq!(lines.next(String::new()).await, Read::End);
        // A continued line is prompted for with an indent.
        assert_eq!(capture.err(), "chat >   chat > chat > ");
        assert_eq!(
            std::fs::read_to_string(&history).expect("kept for recall"),
            r#"["one \ntwo","three"]"#
        );
    }

    #[tokio::test]
    async fn ctrl_c_at_a_line_mode_prompt_drops_the_line_and_leaves_the_command_running() {
        let capture = gpterminal_ui::Capture::plain();
        let dir = tempfile::tempdir().expect("tempdir");
        let interrupts = Interrupts::new();
        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        let mut lines = Piped::new(std::io::BufReader::new(reader), interrupts.token()).prompting(
            capture.term(),
            "code > ".to_owned(),
            &interrupts,
            &dir.path().join("history_code"),
        );

        for _ in 0..2 {
            let mut read = std::pin::pin!(lines.next(String::new()));
            // Polled once, the read is waiting for its line.
            let mut cx = Context::from_waker(Waker::noop());
            assert!(read.as_mut().poll(&mut cx).is_pending());
            assert_eq!(
                interrupts.deliver(Termination::Interrupt),
                Delivery::Operation
            );
            assert_eq!(read.await, Read::Interrupted);
        }
        assert!(!interrupts.token().is_cancelled());

        // The line typed next answers the read that was waiting.
        writer.write_all(b"after all\n").expect("write");
        assert_eq!(lines.next(String::new()).await, line("after all"));
        assert_eq!(capture.err(), "code > \ncode > \ncode > ");

        // With no read waiting, Ctrl-C is the command's again.
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Command
        );
    }

    #[tokio::test]
    async fn without_a_terminal_ctrl_c_is_the_commands() {
        let interrupts = Interrupts::new();
        let (reader, _writer) = std::io::pipe().expect("a pipe");
        let mut lines = Piped::new(std::io::BufReader::new(reader), interrupts.token());
        let mut read = std::pin::pin!(lines.next(String::new()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(read.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            interrupts.deliver(Termination::Interrupt),
            Delivery::Command
        );
        assert_eq!(read.await, Read::End);
    }

    #[tokio::test]
    async fn a_continued_line_the_input_ends_in_is_kept() {
        assert_eq!(all("open \\\n").await, [line("open \n"), Read::End]);
    }

    #[tokio::test]
    async fn bytes_that_are_no_utf8_do_not_end_the_input() {
        let mut lines = Piped::new(
            Cursor::new(b"caf\xe9\nnext\n".to_vec()),
            CancellationToken::new(),
        );
        assert_eq!(lines.next(String::new()).await, line("caf\u{fffd}"));
        assert_eq!(lines.next(String::new()).await, line("next"));
    }

    #[tokio::test]
    async fn the_command_told_to_stop_ends_a_read_that_waits() {
        let stop = CancellationToken::new();
        let (reader, _writer) = std::io::pipe().expect("a pipe");
        let mut lines = Piped::new(std::io::BufReader::new(reader), stop.clone());
        stop.cancel();
        assert_eq!(lines.next(String::new()).await, Read::End);
    }
}
