//! The two ends of the connection: lines in from standard input, events out
//! to standard output.

use std::io::{self, BufRead, BufReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpterminal_ui::Term;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::protocol::Event;

/// How many request lines wait for the server before the reader stops
/// taking more from the client.
const QUEUED_REQUESTS: usize = 64;

/// How much output waits for a client before it is taken to have stopped
/// reading: far more than a busy client falls behind by.
const MOST_QUEUED_BYTES: usize = 64 * 1024 * 1024;

type Write = dyn Fn(&[u8]) -> io::Result<()> + Send + Sync;

/// Where events go. Cheap to clone; every clone writes whole lines to the
/// same place, so events from different tasks never interleave.
#[derive(Clone)]
pub struct Wire {
    write: Arc<Write>,
    gone: CancellationToken,
    /// What waits for the thread that writes, when one does.
    backlog: Option<Arc<Backlog>>,
}

/// The lines handed to the writing thread and not written yet.
#[derive(Default)]
struct Backlog {
    bytes: AtomicUsize,
    emptied: Notify,
}

impl Wire {
    /// Standard output, which in this mode carries protocol lines and
    /// nothing else.
    pub fn to_stdout(term: &Term) -> Wire {
        let term = term.clone();
        // The printer writes a call's bytes in one piece and flushes them.
        Wire::queued(MOST_QUEUED_BYTES, move |line| term.out().raw_bytes(line))
    }

    /// Events written by `write` where they are sent, so that a test reads
    /// them as soon as they are.
    #[cfg(test)]
    pub fn through(write: impl Fn(&[u8]) -> io::Result<()> + Send + Sync + 'static) -> Wire {
        Wire {
            write: Arc::new(write),
            gone: CancellationToken::new(),
            backlog: None,
        }
    }

    /// Events written by `write` on a thread of its own. A write blocks for
    /// as long as the client does not read; on the thread it holds up
    /// neither the requests the client still sends, a `cancel` among them,
    /// nor a signal. More than `most_bytes` waiting means the client has
    /// stopped reading, and it is then treated as gone.
    ///
    /// The thread ends with the last clone of the wire. One blocked in a
    /// write the client never takes ends with the process.
    fn queued(most_bytes: usize, write: impl Fn(&[u8]) -> io::Result<()> + Send + 'static) -> Wire {
        let gone = CancellationToken::new();
        let backlog = Arc::new(Backlog::default());
        let (lines, queue) = std::sync::mpsc::channel::<Vec<u8>>();
        let (writer_gone, writer_backlog) = (gone.clone(), backlog.clone());
        std::thread::spawn(move || {
            for line in queue {
                if write(&line).is_err() {
                    writer_gone.cancel();
                    break;
                }
                let before = writer_backlog.bytes.fetch_sub(line.len(), Ordering::SeqCst);
                if before == line.len() {
                    writer_backlog.emptied.notify_waiters();
                }
            }
        });
        let sending = backlog.clone();
        Wire {
            write: Arc::new(move |line: &[u8]| {
                let queued = sending.bytes.fetch_add(line.len(), Ordering::SeqCst);
                if queued + line.len() > most_bytes {
                    sending.bytes.fetch_sub(line.len(), Ordering::SeqCst);
                    return Err(io::Error::other("the client has stopped reading"));
                }
                lines
                    .send(line.to_vec())
                    .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
            }),
            gone,
            backlog: Some(backlog),
        }
    }

    /// Waits until the events sent so far are written, for no longer than
    /// `patience`, and not for a client that is gone.
    pub async fn flushed(&self, patience: Duration) {
        let Some(backlog) = &self.backlog else {
            return;
        };
        let written = async {
            loop {
                let emptied = backlog.emptied.notified();
                tokio::pin!(emptied);
                // Registered before the look, so an emptying in between
                // is not missed.
                emptied.as_mut().enable();
                if backlog.bytes.load(Ordering::SeqCst) == 0 {
                    return;
                }
                emptied.await;
            }
        };
        tokio::select! {
            () = written => {}
            () = self.gone.cancelled() => {}
            () = tokio::time::sleep(patience) => {}
        }
    }

    pub fn send(&self, event: Event) {
        if self.gone.is_cancelled() {
            return;
        }
        // An event holds text, numbers and JSON values, all of which
        // serialise.
        let Ok(mut line) = serde_json::to_vec(&event) else {
            return;
        };
        line.push(b'\n');
        if (self.write)(&line).is_err() {
            self.gone.cancel();
        }
    }

    /// Cancelled once a line could not be written: the client has closed
    /// its end, or stopped reading, and nothing sent from now on arrives.
    pub fn gone(&self) -> &CancellationToken {
        &self.gone
    }
}

/// The lines of `input`, read on a thread of their own for as long as there
/// are any. The channel closes at the end of the input; a read error is
/// passed on and ends it too.
///
/// A read from a pipe cannot be stopped, so the thread is still waiting in
/// one when the server ends for another reason; the process exits with it.
pub fn request_lines(input: impl Read + Send + 'static) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (lines, queued) = mpsc::channel(QUEUED_REQUESTS);
    tokio::task::spawn_blocking(move || {
        let mut input = BufReader::new(input);
        loop {
            let mut line = Vec::new();
            let read = match input.read_until(b'\n', &mut line) {
                // The last line counts without its line end.
                Ok(0) => break,
                Ok(_) => Ok(line),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => Err(error),
            };
            let failed = read.is_err();
            if lines.blocking_send(read).is_err() || failed {
                break;
            }
        }
    });
    queued
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn lines_arrive_one_by_one_and_the_last_needs_no_line_end() {
        let mut lines = request_lines(&b"{\"type\":\"ping\"}\n\n  \n{\"type\":\"cancel\"}"[..]);
        let mut read = Vec::new();
        while let Some(line) = lines.recv().await {
            read.push(String::from_utf8(line.expect("reads")).expect("UTF-8"));
        }
        assert_eq!(
            read,
            [
                "{\"type\":\"ping\"}\n",
                "\n",
                "  \n",
                "{\"type\":\"cancel\"}"
            ]
        );
    }

    #[tokio::test]
    async fn a_read_error_is_passed_on_and_ends_the_lines() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("the pipe broke"))
            }
        }
        let mut lines = request_lines(Broken);
        let error = lines
            .recv()
            .await
            .expect("the error arrives")
            .expect_err("it is an error");
        assert_eq!(error.to_string(), "the pipe broke");
        assert!(lines.recv().await.is_none());
    }

    #[test]
    fn each_event_is_one_line_and_a_failed_write_marks_the_client_as_gone() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = written.clone();
        let wire = Wire::through(move |line| {
            let mut written = sink.lock().expect("lock");
            if written.len() == 2 {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            written.push(String::from_utf8(line.to_vec()).expect("UTF-8"));
            Ok(())
        });

        wire.send(Event::content("one\ntwo".into()));
        wire.send(Event::pong());
        assert!(!wire.gone().is_cancelled());
        wire.send(Event::pong());
        assert!(wire.gone().is_cancelled());
        wire.send(Event::pong());

        assert_eq!(
            *written.lock().expect("lock"),
            [
                "{\"type\":\"content\",\"delta\":\"one\\ntwo\"}\n",
                "{\"type\":\"pong\"}\n"
            ]
        );
    }

    #[tokio::test]
    async fn queued_events_are_written_in_order_and_waited_for_at_the_end() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let sink = written.clone();
        let wire = Wire::queued(1024 * 1024, move |line| {
            sink.lock().expect("lock").push(line.to_vec());
            Ok(())
        });
        for _ in 0..100 {
            wire.send(Event::pong());
        }
        wire.flushed(Duration::from_secs(60)).await;
        let written = written.lock().expect("lock");
        assert_eq!(written.len(), 100);
        assert!(written.iter().all(|line| line == b"{\"type\":\"pong\"}\n"));
        assert!(!wire.gone().is_cancelled());
    }

    #[tokio::test]
    async fn a_client_that_stops_reading_holds_up_no_sender_and_is_given_up_on() {
        // Every write blocks until the test lets go, as one to a full pipe
        // that nobody reads does.
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let blocked = Mutex::new(blocked);
        let line = serde_json::to_vec(&Event::pong())
            .expect("serialises")
            .len()
            + 1;
        let wire = Wire::queued(10 * line, move |_| {
            let _ = blocked.lock().expect("lock").recv();
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        });
        // Ten lines fit, the one being written among them; the eleventh is
        // one too many.
        for _ in 0..10 {
            wire.send(Event::pong());
        }
        assert!(!wire.gone().is_cancelled());
        // Nothing is waited for once the client is gone.
        wire.send(Event::pong());
        wire.send(Event::pong());
        assert!(wire.gone().is_cancelled());
        wire.flushed(Duration::from_secs(60)).await;
        drop(release);
    }
}
