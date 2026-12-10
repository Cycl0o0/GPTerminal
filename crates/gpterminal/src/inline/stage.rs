//! What the drawing of a turn and the approver have to agree on: the
//! spinner at the bottom of the terminal, and where one block of the
//! transcript ends and the next begins.

use gpterminal_ui::components::Spinner;
use gpterminal_ui::{Printer, Term};

/// The two streams of a [`Term`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Out,
    Err,
}

impl Side {
    pub(super) fn printer(self, term: &Term) -> Printer<'_> {
        match self {
            Side::Out => term.out(),
            Side::Err => term.err(),
        }
    }
}

/// The kinds of block a turn is made of. Blocks of different kinds stand a
/// blank line apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Block {
    /// What the model says.
    Text,
    /// Reasoning, tool calls, notices, approvals.
    Activity,
    /// The closing line of what the turn cost.
    Summary,
}

struct Waiting {
    spinner: Spinner,
    label: String,
}

pub(super) struct Stage {
    waiting: Option<Waiting>,
    /// stdout and stderr are one terminal, so a block on either follows the
    /// last block on the other.
    one_terminal: bool,
    /// The last block printed, per stream; both read the first entry when
    /// the streams are one terminal.
    last: [Option<Block>; 2],
}

impl Stage {
    pub(super) fn new(term: &Term) -> Stage {
        Stage {
            waiting: None,
            one_terminal: term.out().caps().tty && term.err().caps().tty,
            last: [None; 2],
        }
    }

    /// Forgets the blocks of the turn before: a turn starts without a
    /// blank line of its own.
    pub(super) fn open(&mut self) {
        self.waiting = None;
        self.last = [None; 2];
    }

    /// Shows that `label` is under way, in place of whatever was.
    pub(super) fn wait(&mut self, term: &Term, label: impl Into<String>) {
        let label = label.into();
        // The spinner that stood there erases itself first.
        self.waiting = None;
        self.waiting = Some(Waiting {
            spinner: Spinner::start(term, label.clone()),
            label,
        });
    }

    /// Says something else about the same wait, and keeps its time.
    pub(super) fn relabel(&mut self, label: impl Into<String>) {
        if let Some(waiting) = &mut self.waiting {
            waiting.label = label.into();
            waiting.spinner.set_label(waiting.label.clone());
        }
    }

    /// Whether a spinner is up.
    pub(super) fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// Takes the spinner down and says what it was showing, for whoever
    /// wants to put it back.
    pub(super) fn settle(&mut self) -> Option<String> {
        self.waiting.take().map(|waiting| waiting.label)
    }

    fn slot(&self, side: Side) -> usize {
        match (self.one_terminal, side) {
            (true, _) | (false, Side::Out) => 0,
            (false, Side::Err) => 1,
        }
    }

    /// Call before printing a line of `block` on `side`: a block of
    /// another kind above it gets a blank line after it.
    pub(super) fn begin(&mut self, term: &Term, side: Side, block: Block) {
        let slot = self.slot(side);
        if self.last[slot].is_some_and(|last| last != block) {
            // A line that cannot be written is the stream's trouble, and
            // every later write will meet it.
            let _ = side.printer(term).blank();
        }
        self.last[slot] = Some(block);
    }

    /// Call before printing an approval card: it stands apart from whatever
    /// is above it, and the line of the call it was about follows it
    /// directly.
    pub(super) fn begin_card(&mut self, term: &Term) {
        let slot = self.slot(Side::Err);
        if self.last[slot].is_some() {
            let _ = term.err().blank();
        }
        self.last[slot] = Some(Block::Activity);
    }
}
