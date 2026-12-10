//! The keeper of `usage.json`.
//!
//! 3.x loaded the file once per process and rewrote it whole from its own
//! copy, so a long `code` session erased whatever other invocations had
//! recorded meanwhile and the monthly limit undercounted. Here every record
//! takes the lock, reads the file as it is now, adds one call and replaces
//! the file atomically; nothing another process wrote is lost. A file that
//! does not parse is not "the file as it is now": it is moved aside and
//! kept, where 3.x started a new month over it.
//!
//! The tracker never writes to the terminal. What the user should be told
//! (the limit is near, the file could not be read or saved) is queued as
//! [`UsageNotice`] values for the caller to show in its own way.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::ledger::{Billed, Entry};
use super::{BudgetExceeded, TokenUsage, UsageData, UsageSink};
use crate::fsutil::{self, Access, FileLock};
use crate::paths::Paths;
use crate::pricing::PriceTable;
use crate::settings::{EndpointKind, Settings};
use crate::system::Clock;

/// Something about usage the user should see once.
#[derive(Debug, Clone, PartialEq)]
pub enum UsageNotice {
    /// Spending reached `warn_threshold` percent of `cost_limit`.
    NearLimit {
        percent: f64,
        spent: f64,
        limit: f64,
    },
    /// `usage.json` exists but cannot be read or does not parse, so what it
    /// recorded is unknown and does not count toward the limit. `kept_as`
    /// is where a file that does not parse went once a call had to be
    /// recorded: it is moved aside, never overwritten. A file that cannot
    /// be read at all stays where it is, and nothing is written over it.
    Unreadable {
        path: PathBuf,
        reason: String,
        kept_as: Option<PathBuf>,
    },
    /// A call could not be written to `usage.json`. It stays counted in
    /// this process and is written with the next call that can be saved.
    NotSaved { path: PathBuf, reason: String },
}

impl fmt::Display for UsageNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UsageNotice::NearLimit {
                percent,
                spent,
                limit,
            } => write!(
                f,
                "usage at {percent:.0}% of the monthly limit (${spent:.4} / ${limit:.2})"
            ),
            UsageNotice::Unreadable {
                path,
                reason,
                kept_as: None,
            } => write!(
                f,
                "cannot read {} ({reason}); the monthly limit cannot count what it recorded",
                path.display()
            ),
            UsageNotice::Unreadable {
                path,
                reason,
                kept_as: Some(kept_as),
            } => write!(
                f,
                "cannot read {} ({reason}); it is kept as {} and a new file was started",
                path.display(),
                kept_as.display()
            ),
            UsageNotice::NotSaved { path, reason } => write!(
                f,
                "cannot save usage to {} ({reason}); the monthly limit will undercount",
                path.display()
            ),
        }
    }
}

/// How long a writer that was caught mid-write is given to finish.
const SETTLE: Duration = Duration::from_millis(10);

/// Records what model calls cost and enforces the monthly limit.
#[derive(Debug)]
pub struct UsageTracker {
    file: PathBuf,
    clock: Clock,
    prices: PriceTable,
    cost_limit: f64,
    warn_threshold: f64,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    command: Option<String>,
    /// The file as this process last read or wrote it.
    saved: UsageData,
    /// What the file does not hold yet because it could not be written.
    /// Each attempt adds these to the file as it is then, so nothing
    /// another process recorded in the meantime is replaced.
    pending: Vec<Entry>,
    /// The month the limit warning was last given for.
    warned_for: Option<String>,
    reported_unreadable: bool,
    reported_unsaved: bool,
    notices: Vec<UsageNotice>,
}

impl UsageTracker {
    /// A tracker for the state directory of `paths`, with the limit,
    /// warning threshold and price overrides of `settings`.
    pub fn new(paths: &Paths, settings: &Settings, clock: Clock) -> UsageTracker {
        UsageTracker {
            file: paths.usage_file(),
            clock,
            prices: PriceTable::new(settings.model_prices()),
            cost_limit: settings.cost_limit(),
            warn_threshold: settings.warn_threshold(),
            state: Mutex::new(State::default()),
        }
    }

    /// Names the command later calls are attributed to (`chat`, `agent`,
    /// `template:<name>`). `resume` calls this again once it knows what kind
    /// of session it is continuing.
    pub fn set_command(&self, command: &str) {
        self.state().command = Some(command.to_string());
    }

    /// This month's usage as the file has it now, other processes included,
    /// plus whatever this process could not write yet. While the file is
    /// unreadable this is what the process last read of it.
    pub fn usage(&self) -> UsageData {
        let mut state = self.state();
        match self.read() {
            Ok(saved) => state.saved = saved.unwrap_or_default(),
            Err(error) if !std::mem::replace(&mut state.reported_unreadable, true) => {
                state.notices.push(UsageNotice::Unreadable {
                    path: self.file.clone(),
                    reason: error.to_string(),
                    kept_as: None,
                });
            }
            Err(_) => {}
        }
        self.month_with_pending(&state)
    }

    /// Counts generated images. Their cost arrives through
    /// [`UsageSink::record`] like any other call.
    pub fn record_images(&self, count: u64) {
        self.add(|_| Billed::Images(count));
    }

    /// Counts one call to a model billed by the minute of audio: a file
    /// transcription or translation, or a live transcription session. The
    /// usage sink carries tokens only, so the command that made the call
    /// reports its duration here, with the kind of the endpoint that
    /// answered ([`Settings::s2t_endpoint_kind`],
    /// [`Settings::realtime_endpoint_kind`]). A call without a per-minute
    /// price is counted as unpriced.
    pub fn record_audio(&self, model: &str, duration: Duration, endpoint: EndpointKind) {
        let model = model.trim();
        self.add(|_| Billed::Audio {
            model: model.to_string(),
            seconds: duration.as_secs_f64(),
            cost: self.prices.audio_cost(model, duration, endpoint),
        });
    }

    /// What has come up since the last call, oldest first. Each notice is
    /// handed out once.
    pub fn take_notices(&self) -> Vec<UsageNotice> {
        std::mem::take(&mut self.state().notices)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every update leaves the state consistent before it can panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file's contents; `None` when there is no file. A file that does
    /// not parse is read a second time, a moment later, before it is called
    /// unreadable: 3.x rewrites it in place, without a lock, and a read can
    /// land between its truncation and its new contents.
    fn read(&self) -> io::Result<Option<UsageData>> {
        match self.read_once() {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                std::thread::sleep(SETTLE);
                self.read_once()
            }
            result => result,
        }
    }

    fn read_once(&self) -> io::Result<Option<UsageData>> {
        let bytes = match std::fs::read(&self.file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// The month as this process knows it: what it last saw in the file,
    /// moved to the current month, with the unwritten entries on top.
    fn month_with_pending(&self, state: &State) -> UsageData {
        let mut data = state.saved.clone();
        data.roll_over(&self.clock.local_now().month());
        for entry in &state.pending {
            data.add(entry);
        }
        data
    }

    /// Counts one more thing, dated today and attributed to the current
    /// command, and writes the file under the cross-process lock.
    fn add(&self, billed: impl FnOnce(&str) -> Billed) {
        let mut state = self.state();
        let day = self.clock.local_now().date();
        let entry = Entry {
            command: state.command.clone(),
            billed: billed(&day),
            day,
        };
        state.pending.push(entry);
        // Without the lock the cycle still runs: losing a concurrent update
        // is better than losing this one, and the write reports a directory
        // that cannot be written.
        let _lock = FileLock::acquire(&self.file).ok();
        if let Err(error) = self.write_pending(&mut state)
            && !std::mem::replace(&mut state.reported_unsaved, true)
        {
            state.notices.push(UsageNotice::NotSaved {
                path: self.file.clone(),
                reason: error.to_string(),
            });
        }
        self.warn_near_limit(&mut state);
    }

    /// One read-modify-write cycle: the file as it is now, plus everything
    /// pending. Only a file this cycle has read, or the absence of one, is
    /// replaced. A file that does not parse is moved aside first; one that
    /// cannot be read at all is left alone and the entries stay pending.
    fn write_pending(&self, state: &mut State) -> io::Result<()> {
        match self.read() {
            Ok(saved) => state.saved = saved.unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                // Counting goes on from what this process last read of the
                // file, which for a process that never could is nothing.
                self.set_aside(state, &error)?;
            }
            Err(error) => return Err(error),
        }
        let month = self.month_with_pending(state);
        let json = serde_json::to_vec_pretty(&month).map_err(io::Error::other)?;
        fsutil::write_atomic(&self.file, &json, Access::Private)?;
        state.saved = month;
        state.pending.clear();
        Ok(())
    }

    /// Moves a file that does not parse to `usage.json.unreadable-<time>`,
    /// so that the write that follows replaces nothing a repair by hand
    /// could still recover.
    fn set_aside(&self, state: &mut State, reason: &io::Error) -> io::Result<()> {
        let mut name = self
            .file
            .file_name()
            .map(OsString::from)
            .unwrap_or_default();
        name.push(format!(".unreadable-{}", self.clock.local_now().compact()));
        let kept_as = self.file.with_file_name(name);
        std::fs::rename(&self.file, &kept_as)?;
        // This says everything an earlier notice about the same file said.
        state
            .notices
            .retain(|notice| !matches!(notice, UsageNotice::Unreadable { .. }));
        state.reported_unreadable = true;
        state.notices.push(UsageNotice::Unreadable {
            path: self.file.clone(),
            reason: reason.to_string(),
            kept_as: Some(kept_as),
        });
        Ok(())
    }

    /// Queues the limit warning once per month and process. 3.x printed it
    /// after every call past the threshold, straight over full-screen UIs.
    fn warn_near_limit(&self, state: &mut State) {
        let month = self.month_with_pending(state);
        let Some(percent) = month.percent_of(self.cost_limit) else {
            return;
        };
        if percent < self.warn_threshold || state.warned_for.as_ref() == Some(&month.month) {
            return;
        }
        state.notices.push(UsageNotice::NearLimit {
            percent,
            spent: month.total_cost,
            limit: self.cost_limit,
        });
        state.warned_for = Some(month.month);
    }
}

impl UsageSink for UsageTracker {
    /// Checks this month's spending, in the file as it is now, against the
    /// limit. The month is rolled over first: a process that was stopped by
    /// the limit in December runs again in January.
    ///
    /// When the file cannot be read, what it recorded is unknown. The check
    /// then goes by what this process last read of it plus its own calls,
    /// and an [`UsageNotice::Unreadable`] tells the user so. Refusing
    /// instead would stop every command with the one message this check
    /// has, "limit reached", which would not be true, and would leave a
    /// damaged counters file in charge of whether the tool works at all.
    fn check_budget(&self) -> Result<(), BudgetExceeded> {
        if self.cost_limit <= 0.0 {
            return Ok(());
        }
        let spent = self.usage().total_cost;
        if spent >= self.cost_limit {
            return Err(BudgetExceeded {
                limit: self.cost_limit,
                spent,
            });
        }
        Ok(())
    }

    fn record(&self, model: &str, usage: TokenUsage, endpoint: EndpointKind) {
        // Gemini reports `models/<id>`; one model must not become two rows.
        let model = model.trim();
        let model = model.strip_prefix("models/").unwrap_or(model);
        self.add(|day| Billed::Tokens {
            model: model.to_string(),
            usage,
            cost: self.prices.cost(model, usage, day, endpoint),
        });
    }
}

#[cfg(test)]
mod tests;
