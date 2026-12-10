//! Everything the screen shows, and how it changes.
//!
//! [`State::update`] takes one message (a key, an event of the running
//! turn, a tool's question) and the time, changes the state and returns
//! what has to be done outside it: send a message, answer a tool, save.
//! Nothing here touches the terminal, the engine or the disk, so every
//! rule of the interface is a function that tests can call.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use gpterminal_agent::approval::{Approval, ApprovalRequest};
use gpterminal_agent::events::{ContextFill, Event, Level, Notice, Totals, TurnEnd};
use gpterminal_agent::slash::{self, Command};
use gpterminal_ai::assist::Assessment;
use gpterminal_core::settings::{ApprovalMode, Effort};
use gpterminal_ui::components::{Answer, Choice, Dismissed, ErrorBlock, Reason, Status};
use gpterminal_ui::style::Role;
use ratatui::text::{Line, Span};

use super::card::{Asked, Card, Explanation, Taken};
use super::editor::Editor;
use super::menu::{self, Kind, MENU_ROWS, Menu, Wanted};
use super::transcript::{Entry, MARGIN, Paint, ToolCall, Transcript};
use gpterminal_ui::units;

/// The smallest screen the layout holds on.
pub(crate) const MIN_WIDTH: u16 = 40;
pub(crate) const MIN_HEIGHT: u16 = 10;

/// Rows the input box grows to.
const INPUT_ROWS: usize = 8;

/// Rows the mouse wheel moves the transcript by.
pub(crate) const WHEEL_ROWS: isize = 3;

/// How long a line in the footer stays when no key replaces it.
const FLASH: Duration = Duration::from_secs(4);

/// The spinner's frame time, as everywhere in the program.
pub(crate) const SPINNER_FRAME: Duration = Duration::from_millis(80);

/// What the header says about the conversation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Facts {
    /// `chat` or `code`.
    pub(crate) mode: &'static str,
    /// The project a code conversation works in.
    pub(crate) project: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) session: Option<String>,
    pub(crate) model: String,
    pub(crate) effort: Effort,
    pub(crate) approval: ApprovalMode,
    pub(crate) totals: Totals,
    pub(crate) context: ContextFill,
}

/// What the running job is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Doing {
    /// Waiting for the model to say something.
    Asking,
    Thinking,
    Writing,
    Tool(String),
    Compacting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Busy {
    pub(crate) doing: Doing,
    pub(crate) since: Instant,
    /// The user asked for the job to stop. It stays so until the job has
    /// ended, whatever the job reports meanwhile.
    pub(crate) cancelling: bool,
}

pub(crate) enum Msg {
    Key(KeyEvent),
    Paste(String),
    /// The mouse wheel, in rows; negative is up.
    Wheel(isize),
    Resize(u16, u16),
    Tick,
    /// A message to send as if it had been typed and entered.
    Submit(String),
    Agent(Event),
    /// A tool asks; the answer goes back with [`Effect::Answer`].
    Asked {
        id: u64,
        request: ApprovalRequest,
    },
    /// The tool stopped waiting for the answer to this request.
    Withdrawn {
        id: u64,
    },
    /// A line from the conversation's services.
    Notice(String),
    /// A job other than a turn has started.
    Started(Doing),
    /// The running job has ended and the conversation can be used again.
    Idle(Facts),
    Facts(Facts),
    Show(Vec<Entry>),
    /// What the conversation held when the UI came up, and the notes above
    /// the first prompt. The view stays at the end of it.
    Earlier(Vec<Entry>),
    /// `/clear` on a conversation that has something to lose: ask first.
    ConfirmNewConversation,
    /// The conversation was started afresh.
    Cleared,
    /// The user asked to leave and the running job is being stopped first.
    Leaving,
    Flash(String),
    /// The workspace paths that start with `partial`.
    Paths {
        partial: String,
        matches: Vec<String>,
    },
    /// What the model said about the command of card `id`.
    Explained {
        id: u64,
        outcome: Result<Assessment, String>,
    },
}

/// What an update asks the runtime to do.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Effect {
    /// Start a turn with this message.
    Send(String),
    /// Stop the running job.
    Cancel,
    Answer {
        id: u64,
        approval: Approval,
    },
    Run(Command),
    Save,
    NewConversation,
    Explain {
        id: u64,
        command: String,
    },
    ListPaths(String),
    /// The input history changed: write its file.
    Remember,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Flash {
    pub(crate) text: String,
    until: Instant,
}

/// The rows each part of the screen takes, between the header and the
/// footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub(crate) transcript: usize,
    /// The question and keys of the open card.
    pub(crate) prompt: usize,
    pub(crate) menu: usize,
    pub(crate) input: usize,
}

pub(crate) struct State {
    pub(crate) facts: Facts,
    pub(crate) transcript: Transcript,
    pub(crate) editor: Editor,
    pub(crate) menu: Option<Menu>,
    /// Esc closed the list; it stays closed until the input changes.
    menu_dismissed: bool,
    /// The cards waiting for an answer; the first one is on screen.
    cards: VecDeque<Card>,
    /// The rows of the first card's body at the current width.
    card_rows: Vec<Line<'static>>,
    pub(crate) busy: Option<Busy>,
    pub(crate) size: (u16, u16),
    /// The first row of the body on screen.
    top: usize,
    /// The view stays at the end as the body grows.
    follow: bool,
    /// The body grew below the view since the user scrolled up.
    unseen: bool,
    pub(crate) flash: Option<Flash>,
    /// The next Ctrl+C on an empty input leaves.
    quit_armed: bool,
    /// The last key was a Ctrl+D that scrolled, so the next one that finds
    /// the view at the end does not leave.
    scrolled_down_by_key: bool,
    /// `?` on a command card can be answered.
    explainable: bool,
    /// The UI ends as soon as the running job has stopped; the keyboard is
    /// not read until then.
    leaving: bool,
    pub(crate) now: Instant,
}

impl State {
    pub(crate) fn new(
        facts: Facts,
        paint: Paint,
        history: Vec<String>,
        explainable: bool,
        now: Instant,
    ) -> State {
        let mut state = State {
            facts,
            transcript: Transcript::new(paint),
            editor: Editor::new(history),
            menu: None,
            menu_dismissed: false,
            cards: VecDeque::new(),
            card_rows: Vec::new(),
            busy: None,
            size: (paint.caps.width, 24),
            top: 0,
            follow: true,
            unseen: false,
            flash: None,
            quit_armed: false,
            scrolled_down_by_key: false,
            explainable,
            leaving: false,
            now,
        };
        state.resize(paint.caps.width, 24);
        state
    }

    pub(crate) fn card(&self) -> Option<&Card> {
        self.cards.front()
    }

    pub(crate) fn is_leaving(&self) -> bool {
        self.leaving
    }

    /// Whether the screen changes with time alone.
    pub(crate) fn is_animating(&self) -> bool {
        self.busy.is_some() || self.flash.is_some()
    }

    /// `None` when the screen is too small to lay anything out.
    pub(crate) fn geometry(&self) -> Option<Geometry> {
        let (width, height) = self.size;
        if width < MIN_WIDTH || height < MIN_HEIGHT {
            return None;
        }
        // The header, the two rules and the footer.
        let free = usize::from(height) - 4;
        let draft = self.editor.row_count().clamp(1, INPUT_ROWS).min(free - 3);
        let (prompt, input) = match self.cards.front() {
            // The keys are the one part of a card that is nowhere else, so
            // they come first: the draft gives up its rows for them, down
            // to one, and what the card asks about keeps at least one.
            Some(card) => {
                let prompt = card
                    .prompt_lines(self.transcript.paint(), free - 3)
                    .len()
                    .clamp(1, free - 2);
                (prompt, draft.min(free.saturating_sub(prompt + 2)).max(1))
            }
            None => (0, draft),
        };
        let free = free - prompt - input;
        let menu = self
            .menu
            .as_ref()
            .map_or(0, |menu| menu.items.len().min(MENU_ROWS).min(free - 1));
        Some(Geometry {
            transcript: free - menu,
            prompt,
            menu,
            input,
        })
    }

    /// The question and keys of the open card, in the rows the layout
    /// gives them.
    pub(crate) fn prompt_rows(&self) -> Vec<Line<'static>> {
        let (Some(card), Some(geometry)) = (self.cards.front(), self.geometry()) else {
            return Vec::new();
        };
        let mut rows = card.prompt_lines(self.transcript.paint(), geometry.prompt);
        rows.truncate(geometry.prompt);
        rows
    }

    /// The transcript, the open card under it, and the line that says what
    /// is happening: everything that scrolls.
    fn body_total(&self) -> usize {
        let transcript = self.transcript.total();
        let gap = usize::from(transcript > 0);
        if self.cards.front().is_some() {
            transcript + gap + self.card_rows.len()
        } else if self.busy.is_some() {
            transcript + gap + 1
        } else {
            transcript
        }
    }

    /// The rows of the body that are on screen.
    pub(crate) fn body_rows(&self) -> Vec<Line<'static>> {
        let Some(geometry) = self.geometry() else {
            return Vec::new();
        };
        let count = geometry.transcript;
        let mut rows = self.transcript.rows(self.top, count);
        let transcript = self.transcript.total();
        let gap = usize::from(transcript > 0);
        let tail: Vec<Line<'static>> = if self.cards.front().is_some() {
            self.card_rows.clone()
        } else {
            self.activity_line().into_iter().collect()
        };
        if !tail.is_empty() {
            let blank = (gap == 1).then(Line::default);
            let skip = self.top.saturating_sub(transcript);
            rows.extend(
                blank
                    .into_iter()
                    .chain(tail)
                    .skip(skip)
                    .take(count.saturating_sub(rows.len())),
            );
        }
        rows
    }

    /// Rows of the body below the screen.
    pub(crate) fn rows_below(&self) -> usize {
        let shown = self.geometry().map_or(0, |geometry| geometry.transcript);
        self.body_total().saturating_sub(self.top + shown)
    }

    /// The body grew below the view while the user was reading further up.
    pub(crate) fn has_unseen(&self) -> bool {
        self.unseen
    }

    fn activity_line(&self) -> Option<Line<'static>> {
        let busy = self.busy.as_ref()?;
        let look = self.transcript.paint().look();
        let running = self.now.saturating_duration_since(busy.since);
        let frames = look.glyphs.spinner;
        let frame = (running.as_millis() / SPINNER_FRAME.as_millis()) as usize % frames.len();
        let label = if busy.cancelling {
            "cancelling".to_owned()
        } else {
            match &busy.doing {
                Doing::Asking => format!("asking {}", self.facts.model),
                Doing::Thinking => "thinking".to_owned(),
                Doing::Writing => "writing".to_owned(),
                Doing::Tool(name) => format!("running {name}"),
                Doing::Compacting => "compacting the conversation".to_owned(),
            }
        };
        let mut text = format!("{label}{}", look.glyphs.ellipsis);
        if running >= Duration::from_secs(2) {
            text.push(' ');
            text.push_str(&units::clock(running));
        }
        Some(Line::from(vec![
            Span::raw(" ".repeat(MARGIN)),
            Span::styled(frames[frame], look.style(Role::Accent)),
            Span::raw(" "),
            Span::styled(text, look.style(Role::Dim)),
        ]))
    }

    /// Applies one message and says what has to happen outside the state.
    pub(crate) fn update(&mut self, msg: Msg, now: Instant) -> Vec<Effect> {
        self.now = now;
        let total_before = self.body_total();
        // A card or a page of output that this message opens from its top
        // is not output that arrived behind the user's back.
        let was_reading_above = !self.follow;
        let effects = match msg {
            Msg::Key(key) => self.key(key),
            Msg::Paste(text) => self.paste(&text),
            Msg::Wheel(rows) => {
                self.scroll_by(rows);
                Vec::new()
            }
            Msg::Resize(width, height) => {
                self.resize(width, height);
                Vec::new()
            }
            Msg::Tick => {
                if self.flash.as_ref().is_some_and(|flash| now >= flash.until) {
                    self.flash = None;
                }
                Vec::new()
            }
            Msg::Submit(text) => self.submit(&text),
            Msg::Agent(event) => {
                self.agent(event);
                Vec::new()
            }
            Msg::Asked { id, request } => {
                self.cards
                    .push_back(Card::for_request(id, request, self.explainable, now));
                if self.cards.len() == 1 {
                    self.menu = None;
                    self.show_front_card();
                }
                Vec::new()
            }
            Msg::Withdrawn { id } => {
                self.withdraw(id);
                Vec::new()
            }
            Msg::Notice(text) => {
                self.transcript.push(Entry::Status(Status::caution(text)));
                Vec::new()
            }
            Msg::Started(doing) => {
                self.busy = Some(Busy {
                    doing,
                    since: now,
                    cancelling: false,
                });
                Vec::new()
            }
            Msg::Idle(facts) => {
                self.facts = facts;
                self.busy = None;
                // Whatever the job still asked about, nobody waits for it.
                let stale: Vec<u64> = self
                    .cards
                    .iter()
                    .filter(|card| matches!(card.asked, Asked::Tool(_)))
                    .map(|card| card.id)
                    .collect();
                for id in stale {
                    self.withdraw(id);
                }
                Vec::new()
            }
            Msg::Facts(facts) => {
                self.facts = facts;
                Vec::new()
            }
            Msg::Show(entries) => {
                self.show(entries);
                Vec::new()
            }
            Msg::Earlier(entries) => {
                for entry in entries {
                    self.transcript.push(entry);
                }
                self.follow = true;
                Vec::new()
            }
            Msg::ConfirmNewConversation => {
                self.confirm_new_conversation();
                Vec::new()
            }
            Msg::Cleared => {
                self.transcript.clear();
                self.top = 0;
                self.follow = true;
                Vec::new()
            }
            Msg::Leaving => {
                self.leaving = true;
                if let Some(busy) = &mut self.busy {
                    busy.cancelling = true;
                }
                Vec::new()
            }
            Msg::Flash(text) => {
                self.say(text);
                Vec::new()
            }
            Msg::Paths { partial, matches } => {
                self.paths_arrived(&partial, matches);
                Vec::new()
            }
            Msg::Explained { id, outcome } => {
                if let Some(card) = self.cards.iter_mut().find(|card| card.id == id) {
                    card.explanation = match outcome {
                        Ok(assessment) => Explanation::Given(assessment),
                        Err(reason) => Explanation::Failed(reason),
                    };
                    // The card got taller: the command and what the policy
                    // decided stay in view, not the model's words.
                    self.draw_card();
                    self.anchor_card();
                }
                Vec::new()
            }
        };
        self.transcript.layout(now);
        self.settle_scroll(was_reading_above && self.body_total() > total_before);
        effects
    }

    /// Adds what a command printed. Output taller than the screen is shown
    /// from its top, like a page that was just opened.
    fn show(&mut self, entries: Vec<Entry>) {
        self.transcript.layout(self.now);
        let start = self.transcript.total();
        for entry in entries {
            self.transcript.push(entry);
        }
        self.transcript.layout(self.now);
        let shown = self.geometry().map_or(0, |geometry| geometry.transcript);
        let starts_blank = self
            .transcript
            .rows(start, 1)
            .first()
            .is_some_and(|row| row.width() == 0);
        let first = start + usize::from(starts_blank);
        if self.cards.front().is_none() && self.transcript.total() - first > shown {
            self.follow = false;
            self.top = first;
        } else {
            self.follow = true;
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.flash = Some(Flash {
            text: text.into(),
            until: self.now + FLASH,
        });
    }

    fn resize(&mut self, width: u16, height: u16) {
        let was_hidden = self.geometry().is_none();
        self.size = (width, height);
        let mut paint = *self.transcript.paint();
        paint.caps.width = width;
        self.transcript.set_paint(paint);
        // The prompt glyph with its spaces, and one column kept free.
        self.editor
            .set_width(usize::from(width).saturating_sub(MARGIN + 3));
        self.draw_card();
        if self.cards.front().is_none() {
            return;
        }
        // Everything above the card wrapped anew, so the row it began at
        // is another one now.
        self.anchor_card();
        let now = self.now;
        if was_hidden
            && self.geometry().is_some()
            && let Some(card) = self.cards.front_mut()
        {
            card.on_screen(now);
        }
    }

    fn draw_card(&mut self) {
        self.card_rows = match self.cards.front() {
            Some(card) => card.body(self.transcript.paint()),
            None => Vec::new(),
        };
    }

    /// Puts the first waiting card on screen. Its wait for a quiet keyboard
    /// starts now, however long it stood behind another card.
    fn show_front_card(&mut self) {
        let now = self.now;
        if let Some(card) = self.cards.front_mut() {
            card.on_screen(now);
        }
        self.draw_card();
        self.anchor_card();
    }

    /// Puts the view on the card at the front: its end when it fits, its
    /// beginning when it does not, so that what is asked about is read from
    /// the top.
    fn anchor_card(&mut self) {
        if self.cards.front().is_none() {
            self.follow = true;
            return;
        }
        self.transcript.layout(self.now);
        let shown = self.geometry().map_or(0, |geometry| geometry.transcript);
        if self.card_rows.len() > shown {
            let transcript = self.transcript.total();
            self.follow = false;
            self.top = transcript + usize::from(transcript > 0);
        } else {
            self.follow = true;
        }
    }

    fn max_top(&self) -> usize {
        let shown = self.geometry().map_or(0, |geometry| geometry.transcript);
        self.body_total().saturating_sub(shown)
    }

    /// Puts the view where it belongs after a change. `grew_unwatched` says
    /// the body got longer while the user was reading further up.
    fn settle_scroll(&mut self, grew_unwatched: bool) {
        let max_top = self.max_top();
        if self.follow {
            self.top = max_top;
            self.unseen = false;
        } else {
            self.top = self.top.min(max_top);
            if self.top == max_top && self.cards.front().is_none() {
                self.follow = true;
                self.unseen = false;
            } else if grew_unwatched {
                self.unseen = true;
            }
        }
    }

    /// Moves the view by `rows`; returns whether it moved.
    fn scroll_by(&mut self, rows: isize) -> bool {
        self.transcript.layout(self.now);
        let max_top = self.max_top();
        let from = self.top.min(max_top);
        let to = from.saturating_add_signed(rows).min(max_top);
        self.top = to;
        self.follow = to == max_top;
        if self.follow {
            self.unseen = false;
        }
        to != from
    }

    fn page(&self) -> isize {
        let shown = self.geometry().map_or(1, |geometry| geometry.transcript);
        isize::try_from(shown.saturating_sub(1).max(1)).unwrap_or(isize::MAX)
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        if key.kind == KeyEventKind::Release || self.leaving {
            return Vec::new();
        }
        self.flash = None;
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let scrolled_down_by_key = std::mem::take(&mut self.scrolled_down_by_key);
        if self.geometry().is_none() {
            return self.key_unseen(key, control);
        }
        // Keys that read and never answer or edit, in every state.
        match key.code {
            KeyCode::PageUp => {
                self.scroll_by(-self.page());
                return Vec::new();
            }
            KeyCode::PageDown => {
                self.scroll_by(self.page());
                return Vec::new();
            }
            KeyCode::Char('u') if control => {
                self.scroll_by(-self.page() / 2 - 1);
                return Vec::new();
            }
            KeyCode::Home if control => {
                self.scroll_by(isize::MIN);
                return Vec::new();
            }
            KeyCode::End if control => {
                self.scroll_by(isize::MAX);
                return Vec::new();
            }
            KeyCode::Char('o') if control => {
                let mut paint = *self.transcript.paint();
                paint.tool_detail = !paint.tool_detail;
                self.transcript.set_paint(paint);
                return Vec::new();
            }
            KeyCode::Char('t') if control => {
                let mut paint = *self.transcript.paint();
                paint.thinking = !paint.thinking;
                self.transcript.set_paint(paint);
                return Vec::new();
            }
            _ => {}
        }
        if self.cards.front().is_some() {
            self.quit_armed = false;
            return self.card_key(key);
        }
        let quit_armed = std::mem::take(&mut self.quit_armed);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Char('c') if control => self.interrupt(quit_armed),
            KeyCode::Esc => self.escape(),
            KeyCode::Char('x') if control => self.escape(),
            KeyCode::Char('d') if control => {
                if self.scroll_by(self.page() / 2 + 1) {
                    self.scrolled_down_by_key = true;
                } else if !self.editor.is_empty() {
                    self.editor.delete();
                    return self.edited();
                } else if !scrolled_down_by_key {
                    return vec![Effect::Quit];
                }
                Vec::new()
            }
            KeyCode::Char('s') if control => vec![Effect::Save],
            KeyCode::Char('n') if control => {
                self.ask_for_new_conversation();
                Vec::new()
            }
            KeyCode::Char('j') if control => self.insert("\n"),
            KeyCode::Enter if alt || shift => self.insert("\n"),
            KeyCode::Enter => self.enter(),
            KeyCode::Tab => self.accept(false),
            KeyCode::Up => {
                match &mut self.menu {
                    Some(menu) => menu.select_previous(),
                    None => {
                        self.editor.up();
                        return self.edited();
                    }
                }
                Vec::new()
            }
            KeyCode::Down => {
                match &mut self.menu {
                    Some(menu) => menu.select_next(),
                    None => {
                        self.editor.down();
                        return self.edited();
                    }
                }
                Vec::new()
            }
            KeyCode::Home if self.editor.is_empty() => {
                self.scroll_by(isize::MIN);
                Vec::new()
            }
            KeyCode::End if self.editor.is_empty() => {
                self.scroll_by(isize::MAX);
                Vec::new()
            }
            _ => {
                if self.edit(key, control, alt) {
                    self.edited()
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// A key on a screen too small to show anything. Nothing is answered,
    /// typed or sent unseen; what stops things still does.
    fn key_unseen(&mut self, key: KeyEvent, control: bool) -> Vec<Effect> {
        let escape = key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('x'));
        let interrupt = control && key.code == KeyCode::Char('c');
        let quit_armed = std::mem::take(&mut self.quit_armed);
        if self.cards.front().is_some() {
            return if escape {
                self.answer(Answer::no(Reason::Dismissed(Dismissed::Escaped)))
            } else if interrupt {
                self.answer(Answer::no(Reason::Dismissed(Dismissed::Interrupted)))
            } else {
                Vec::new()
            };
        }
        if interrupt {
            return self.interrupt(quit_armed);
        }
        if escape {
            return self.escape();
        }
        if control && key.code == KeyCode::Char('d') && self.editor.is_empty() {
            return vec![Effect::Quit];
        }
        Vec::new()
    }

    /// Ctrl+C with no card open: it stops the running job, else empties
    /// the input, else leaves on the second press. `quit_armed` says the
    /// key before this one was a Ctrl+C too.
    fn interrupt(&mut self, quit_armed: bool) -> Vec<Effect> {
        self.quit_armed = true;
        if self.busy.as_ref().is_some_and(|busy| !busy.cancelling) {
            return self.cancel();
        }
        if !self.editor.is_empty() {
            self.editor.clear();
            self.menu = None;
        } else if quit_armed {
            return vec![Effect::Quit];
        } else {
            self.say("press ctrl+c again to quit");
        }
        Vec::new()
    }

    /// The keys that change the input or move in it. Returns whether `key`
    /// was one.
    fn edit(&mut self, key: KeyEvent, control: bool, alt: bool) -> bool {
        match key.code {
            KeyCode::Char('a') if control => self.editor.move_to_line_start(),
            KeyCode::Char('e') if control => self.editor.move_to_line_end(),
            KeyCode::Char('k') if control => self.editor.delete_to_line_end(),
            KeyCode::Char('w') if control => self.editor.delete_word_left(),
            KeyCode::Char('b') if alt => self.editor.word_left(),
            KeyCode::Char('f') if alt => self.editor.word_right(),
            // Control and Alt together are AltGr, which types a character
            // on many keyboards.
            KeyCode::Char(typed) if control == alt => {
                let mut utf8 = [0; 4];
                self.editor.insert(typed.encode_utf8(&mut utf8));
            }
            KeyCode::Backspace if alt || control => self.editor.delete_word_left(),
            KeyCode::Backspace => self.editor.backspace(),
            KeyCode::Delete => self.editor.delete(),
            KeyCode::Left if control || alt => self.editor.word_left(),
            KeyCode::Right if control || alt => self.editor.word_right(),
            KeyCode::Left => self.editor.left(),
            KeyCode::Right => self.editor.right(),
            KeyCode::Home => self.editor.move_to_line_start(),
            KeyCode::End => self.editor.move_to_line_end(),
            _ => return false,
        }
        true
    }

    fn insert(&mut self, text: &str) -> Vec<Effect> {
        self.editor.insert(text);
        self.edited()
    }

    fn paste(&mut self, text: &str) -> Vec<Effect> {
        if self.leaving || self.geometry().is_none() {
            return Vec::new();
        }
        self.flash = None;
        let now = self.now;
        match self.cards.front_mut() {
            None => self.insert(text),
            Some(card) => {
                let taken = card.pasted(now);
                self.take(taken)
            }
        }
    }

    /// The input changed or the cursor moved: the list above it follows.
    fn edited(&mut self) -> Vec<Effect> {
        self.menu_dismissed = false;
        self.follow_input()
    }

    fn follow_input(&mut self) -> Vec<Effect> {
        if self.menu_dismissed {
            return Vec::new();
        }
        match menu::wanted(self.editor.text(), self.editor.cursor()) {
            Wanted::Nothing => {
                self.menu = None;
                Vec::new()
            }
            Wanted::Menu(menu) => {
                self.menu = Some(menu);
                Vec::new()
            }
            Wanted::Paths {
                partial, replaces, ..
            } => {
                // The list of the prefix before this one stays until the
                // file system has answered for the new one: what of it
                // still matches, for the word as it is now.
                self.menu = match self.menu.take() {
                    Some(menu) if menu.kind == Kind::Paths => menu.narrowed(&partial, replaces),
                    _ => None,
                };
                vec![Effect::ListPaths(partial)]
            }
        }
    }

    fn paths_arrived(&mut self, partial: &str, matches: Vec<String>) {
        if self.menu_dismissed || self.cards.front().is_some() {
            return;
        }
        // Typing went on meanwhile; the answer for what is there now is on
        // its way.
        if let Wanted::Paths {
            partial: current,
            replaces,
            escaped,
        } = menu::wanted(self.editor.text(), self.editor.cursor())
            && current == partial
        {
            self.menu = menu::paths(matches, replaces, escaped);
        }
    }

    fn escape(&mut self) -> Vec<Effect> {
        if self.menu.take().is_some() {
            self.menu_dismissed = true;
            return Vec::new();
        }
        if self.busy.as_ref().is_some_and(|busy| !busy.cancelling) {
            return self.cancel();
        }
        Vec::new()
    }

    fn cancel(&mut self) -> Vec<Effect> {
        if let Some(busy) = &mut self.busy {
            busy.cancelling = true;
        }
        vec![Effect::Cancel]
    }

    fn enter(&mut self) -> Vec<Effect> {
        if self.menu.is_some() {
            return self.accept(true);
        }
        self.send_input()
    }

    fn send_input(&mut self) -> Vec<Effect> {
        let text = self.editor.text();
        if text.trim().is_empty() {
            return Vec::new();
        }
        if self.busy.is_some()
            && !text.starts_with('/')
            && !text.trim().eq_ignore_ascii_case("exit")
        {
            self.say("a turn is running: esc cancels it");
            return Vec::new();
        }
        let text = self.editor.take();
        self.menu = None;
        self.submit(&text)
    }

    /// Takes the selected item of the list into the input; with `run`, a
    /// line that is complete with it is sent.
    fn accept(&mut self, run: bool) -> Vec<Effect> {
        let Some(menu) = self.menu.take() else {
            return Vec::new();
        };
        // A list made for another word would be put into this one.
        if !menu.fits(self.editor.text(), self.editor.cursor()) {
            return Vec::new();
        }
        let item = &menu.items[menu.selected];
        let runs = run && item.runs;
        let more_to_type = match menu.kind {
            Kind::Commands => !runs,
            Kind::Values => false,
            // A path in a message is followed by the rest of it; a file
            // given to `/add` is the end of the line.
            Kind::Paths => !item.runs && !item.insert.ends_with('/'),
        };
        let mut insert = item.insert.clone();
        if more_to_type {
            insert.push(' ');
        }
        self.editor.replace(menu.replaces.clone(), &insert);
        if runs {
            self.send_input()
        } else {
            self.edited()
        }
    }

    fn submit(&mut self, text: &str) -> Vec<Effect> {
        // Only the end is trimmed before the line is read: a message that
        // has to begin with a slash is typed with a space before it.
        let line = text.trim_end();
        if line.trim().is_empty() {
            return Vec::new();
        }
        let mut effects = Vec::new();
        if self.editor.remember(line) {
            effects.push(Effect::Remember);
        }
        match slash::parse(line) {
            Some(Ok(Command::Quit)) => effects.push(Effect::Quit),
            Some(Ok(command)) => effects.push(Effect::Run(command)),
            Some(Err(error)) => {
                self.transcript.push(Entry::Failure(
                    ErrorBlock::new(error.to_string()).hint(error.hint()),
                ));
                self.follow = true;
            }
            None => {
                let message = line.trim().to_owned();
                self.transcript.push(Entry::User(message.clone()));
                self.busy = Some(Busy {
                    doing: Doing::Asking,
                    since: self.now,
                    cancelling: false,
                });
                self.follow = true;
                effects.push(Effect::Send(message));
            }
        }
        effects
    }

    fn ask_for_new_conversation(&mut self) {
        let started = self
            .transcript
            .entries()
            .any(|entry| matches!(entry, Entry::User(_) | Entry::Answer(_)));
        if !started {
            self.say("this is a new conversation already");
            return;
        }
        self.confirm_new_conversation();
    }

    /// Asks before the conversation is given up, saying what becomes of it.
    fn confirm_new_conversation(&mut self) {
        if matches!(
            self.cards.front().map(|card| &card.asked),
            Some(Asked::NewConversation { .. })
        ) {
            return;
        }
        let detail = match &self.facts.session {
            Some(name) => {
                format!("The new one takes the place of this one in the saved session {name}.")
            }
            None => "This one is not saved under a name and will be gone; ctrl+s saves it first."
                .to_owned(),
        };
        self.cards
            .push_front(Card::new_conversation(detail, self.now));
        self.menu = None;
        self.show_front_card();
    }

    fn card_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => {
                self.scroll_by(-1);
            }
            KeyCode::Down => {
                self.scroll_by(1);
            }
            KeyCode::Home => {
                self.scroll_by(isize::MIN);
            }
            KeyCode::End => {
                self.scroll_by(isize::MAX);
            }
            KeyCode::Char('d') if control => {
                self.scroll_by(self.page() / 2 + 1);
            }
            // Never typing, so never dropped as typing: these decline as
            // soon as they are pressed.
            KeyCode::Esc => return self.answer(Answer::no(Reason::Dismissed(Dismissed::Escaped))),
            KeyCode::Char('x') if control => {
                return self.answer(Answer::no(Reason::Dismissed(Dismissed::Escaped)));
            }
            KeyCode::Char('c') if control => {
                return self.answer(Answer::no(Reason::Dismissed(Dismissed::Interrupted)));
            }
            _ => {
                let now = self.now;
                if let Some(card) = self.cards.front_mut() {
                    let taken = card.key(key, now);
                    return self.take(taken);
                }
            }
        }
        Vec::new()
    }

    /// Acts on what the card on screen made of a key or a paste.
    fn take(&mut self, taken: Taken) -> Vec<Effect> {
        match taken {
            Taken::Answer(answer) => self.answer(answer),
            Taken::Typing => {
                self.say("typing ignored: press tab, wait a moment, then answer");
                Vec::new()
            }
            Taken::Nothing => Vec::new(),
        }
    }

    /// Takes `answer` as the answer to the card on screen.
    fn answer(&mut self, answer: Answer) -> Vec<Effect> {
        let Some(card) = self.cards.front_mut() else {
            return Vec::new();
        };
        if answer.choice == Choice::Explain {
            let Some(command) = card.command().map(str::to_owned) else {
                return Vec::new();
            };
            if card.explanation != Explanation::NotAsked {
                return Vec::new();
            }
            card.explanation = Explanation::Asking;
            let id = card.id;
            self.draw_card();
            return vec![Effect::Explain { id, command }];
        }
        let Some(card) = self.cards.pop_front() else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        match card.asked {
            Asked::Tool(_) => {
                self.record(&card, &answer);
                let approval = match answer.choice {
                    Choice::Yes => Approval::Yes,
                    Choice::Always => Approval::Always,
                    _ => Approval::No,
                };
                effects.push(Effect::Answer {
                    id: card.id,
                    approval,
                });
                // Esc and Ctrl+C mean on a card what they mean beside it:
                // the turn that asked is stopped. `n` declines and lets it
                // go on.
                if matches!(
                    answer.reason,
                    Reason::Dismissed(Dismissed::Escaped | Dismissed::Interrupted)
                ) && self.busy.as_ref().is_some_and(|busy| !busy.cancelling)
                {
                    effects.extend(self.cancel());
                }
            }
            Asked::NewConversation { .. } => {
                if answer.is_yes() {
                    effects.push(Effect::NewConversation);
                }
            }
        }
        self.show_front_card();
        effects
    }

    /// Leaves the answered question in the transcript as one line, under
    /// the call that asked it.
    fn record(&mut self, card: &Card, answer: &Answer) {
        let line = card.prompt.record(answer, &self.transcript.paint().look());
        match self.transcript.open_tool_mut() {
            Some(call) => call.records.push(line),
            None => self.transcript.push(Entry::Record(line)),
        }
    }

    fn withdraw(&mut self, id: u64) {
        let Some(index) = self.cards.iter().position(|card| card.id == id) else {
            return;
        };
        let Some(card) = self.cards.remove(index) else {
            return;
        };
        self.record(
            &card,
            &Answer::no(Reason::Dismissed(Dismissed::Interrupted)),
        );
        if index == 0 {
            self.show_front_card();
        }
    }

    fn agent(&mut self, event: Event) {
        let now = self.now;
        match event {
            Event::Thinking { delta } => {
                self.transcript.finish_answer();
                self.transcript.think(&delta, now);
                self.doing(Doing::Thinking);
            }
            Event::Text { delta } => {
                self.transcript.finish_thought(now);
                self.transcript.write_answer(&delta);
                self.doing(Doing::Writing);
            }
            Event::ToolStarted {
                id,
                name,
                arguments,
            } => {
                self.close_live(now);
                self.transcript
                    .push(Entry::Tool(ToolCall::started(&id, &name, &arguments)));
                self.doing(Doing::Tool(name));
            }
            Event::ToolOutput { id, chunk } => {
                if let Some(call) = self.transcript.tool_mut(&id) {
                    call.push_output(&chunk);
                }
            }
            Event::ToolFinished { id, name, outcome } => {
                match self.transcript.tool_mut(&id) {
                    Some(call) => call.outcome = Some(outcome),
                    None => {
                        let mut call = ToolCall::started(&id, &name, "");
                        call.outcome = Some(outcome);
                        self.transcript.push(Entry::Tool(call));
                    }
                }
                self.doing(Doing::Asking);
            }
            Event::Retry(notice) => {
                self.transcript.push(Entry::Status(Status::caution(format!(
                    "{}; trying again in {} (attempt {} of {})",
                    notice.error,
                    units::duration(notice.delay),
                    notice.attempt + 1,
                    notice.max_attempts
                ))));
            }
            Event::Usage(report) => {
                self.facts.totals = report.session;
                self.facts.context = report.context;
            }
            Event::Notice(notice) => {
                self.close_live(now);
                if notice == Notice::Compacting {
                    self.doing(Doing::Compacting);
                }
                let text = notice.to_string();
                self.transcript.push(Entry::Status(match notice.level() {
                    Level::Info => Status::info(text),
                    Level::Warning => Status::caution(text),
                }));
            }
            Event::Finished { end } => {
                self.close_live(now);
                match end {
                    // These came with a notice that said so.
                    TurnEnd::Complete
                    | TurnEnd::Stopped { .. }
                    | TurnEnd::RoundCap { .. }
                    | TurnEnd::StepLimit { .. } => {}
                    TurnEnd::Cancelled => {
                        self.transcript.push(Entry::Status(Status::info(
                            "cancelled; what had arrived is kept",
                        )));
                    }
                    TurnEnd::Failed(error) => {
                        let mut block = ErrorBlock::new(error.to_string());
                        if let Some(hint) = error.hint() {
                            block = block.hint(hint);
                        }
                        self.transcript.push(Entry::Failure(block));
                    }
                    TurnEnd::EmptyMessage => {
                        self.transcript
                            .push(Entry::Status(Status::info("nothing was sent")));
                    }
                }
            }
        }
    }

    /// Ends the reasoning and the answer that were arriving: what follows
    /// is something else.
    fn close_live(&mut self, now: Instant) {
        self.transcript.finish_thought(now);
        self.transcript.finish_answer();
    }

    fn doing(&mut self, doing: Doing) {
        if let Some(busy) = &mut self.busy {
            busy.doing = doing;
        }
    }
}
