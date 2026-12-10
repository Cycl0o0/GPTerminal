//! Input piped to a command that documents reading it (`vibe`, `risk`).

use std::io::Read;
use std::time::Duration;

use gpterminal_core::Failure;
use gpterminal_ui::components::Status;
use tokio_util::sync::CancellationToken;

use crate::context::Ctx;

/// The most that is read. The input is held in memory, and `vibe` hands it
/// on to the command it runs; a file larger than this is better named in
/// the request than piped through.
const LIMIT: u64 = 32 * 1024 * 1024;

/// How long the input may take to end before the wait is explained. A pipe
/// that carries something ends well within it.
const PATIENCE: Duration = Duration::from_secs(1);

/// What an empty input is redirected from, on this system.
const EMPTY_INPUT: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Standard input read to its end, or `None` when it is a terminal: a
/// person at the keyboard is not a pipe to drain.
///
/// An input that is neither a terminal nor ever closed (inherited from a
/// cron job, a CI step, another program) keeps the command waiting with
/// nothing on the screen, so the wait is said once.
pub(crate) async fn standard_input(ctx: &Ctx) -> anyhow::Result<Option<Vec<u8>>> {
    if ctx.term.stdin_is_terminal() {
        return Ok(None);
    }
    let still_open = || {
        // A line that cannot be printed changes nothing about the wait.
        let _ = ctx.term.err().show(&Status::info(format!(
            "waiting for standard input to end; add `< {EMPTY_INPUT}` if nothing is piped in"
        )));
    };
    let bytes = read(
        std::io::stdin(),
        &ctx.interrupts.token(),
        PATIENCE,
        still_open,
    )
    .await?;
    Ok(Some(bytes))
}

/// Everything `input` holds. `still_open` is called once if the input has
/// not ended after `patience`. A read from a pipe nobody writes to cannot
/// be stopped: when `stop` fires the command stops waiting for it instead,
/// and the process ends with the thread still blocked.
async fn read(
    input: impl Read + Send + 'static,
    stop: &CancellationToken,
    patience: Duration,
    still_open: impl FnOnce(),
) -> Result<Vec<u8>, Failure> {
    let reading = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        input.take(LIMIT + 1).read_to_end(&mut bytes).map(|_| bytes)
    });
    tokio::pin!(reading);
    let read = tokio::select! {
        read = &mut reading => read,
        () = stop.cancelled() => return Err(Failure::interrupted()),
        () = tokio::time::sleep(patience) => {
            still_open();
            tokio::select! {
                read = &mut reading => read,
                () = stop.cancelled() => return Err(Failure::interrupted()),
            }
        }
    };
    let bytes = read
        .map_err(|error| Failure::new("reading standard input failed").with_source(error))?
        .map_err(|error| Failure::new("cannot read standard input").with_source(error))?;
    if bytes.len() as u64 > LIMIT {
        return Err(Failure::new(format!(
            "the piped input is larger than {} MiB",
            LIMIT / (1024 * 1024)
        ))
        .with_hint("save it to a file and name the file in the request"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Longer than any test runs: the wait is never explained.
    const FOREVER: Duration = Duration::from_secs(3600);

    /// An input that ends when the sender is dropped.
    struct Held(std::sync::mpsc::Receiver<()>);

    impl Read for Held {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    #[tokio::test]
    async fn input_is_read_whole_and_too_much_of_it_is_refused() {
        let stop = CancellationToken::new();
        let bytes = read(&b"a\xffb\n"[..], &stop, FOREVER, || {
            panic!("an input that ends at once needs no explanation")
        })
        .await
        .expect("read");
        assert_eq!(bytes, b"a\xffb\n");

        let endless = std::io::repeat(b'x');
        let refused = read(endless, &stop, FOREVER, || {})
            .await
            .expect_err("over the limit");
        assert_eq!(refused.message(), "the piped input is larger than 32 MiB");
        assert!(refused.hint().is_some());
    }

    #[tokio::test]
    async fn a_read_that_never_ends_is_left_when_the_command_is_stopped() {
        let (release, held) = std::sync::mpsc::channel();
        let stop = CancellationToken::new();
        stop.cancel();
        let stopped = read(Held(held), &stop, FOREVER, || {})
            .await
            .expect_err("interrupted");
        assert_eq!(stopped.exit_code(), 130);
        drop(release);
    }

    #[tokio::test]
    async fn an_input_that_stays_open_is_explained_once_and_still_read() {
        // The input ends only once the wait has been explained, so the
        // explanation is what the read is seen to have waited for.
        let (release, held) = std::sync::mpsc::channel();
        let mut explained = 0;
        let bytes = read(
            Held(held),
            &CancellationToken::new(),
            Duration::from_millis(1),
            || {
                explained += 1;
                drop(release);
            },
        )
        .await
        .expect("the input ends");
        assert_eq!(bytes, b"");
        assert_eq!(explained, 1);
    }
}
