//! Which rows of the dashboard's body are on screen, and the keys that
//! move them. 3.x drew everything from the top and cut off whatever did not
//! fit, totals included.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};

/// Rows one turn of the mouse wheel moves.
const WHEEL: usize = 3;

/// What the dashboard does after an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    Stay,
    Redraw,
    Leave,
}

#[derive(Debug, Default)]
pub(super) struct Viewport {
    /// The first row of the body on screen.
    top: usize,
    /// Rows in the body.
    length: usize,
    /// Rows of the screen the body has.
    height: usize,
}

impl Viewport {
    /// Takes the size of the body and of its place on screen, as the last
    /// frame laid them out. The view stays where it was unless the body no
    /// longer reaches that far.
    pub fn fit(&mut self, length: usize, height: usize) {
        self.length = length;
        self.height = height;
        self.top = self.top.min(self.last_top());
    }

    pub fn top(&self) -> usize {
        self.top
    }

    /// The body is longer than its place on screen.
    pub fn scrolls(&self) -> bool {
        self.length > self.height
    }

    /// The rows on screen, counted from one, and the length of the body.
    pub fn position(&self) -> (usize, usize, usize) {
        let last = (self.top + self.height).min(self.length);
        (self.top + 1, last, self.length)
    }

    fn last_top(&self) -> usize {
        self.length.saturating_sub(self.height)
    }

    /// One screen less a row, so the row that was last stays in sight.
    fn page(&self) -> usize {
        self.height.saturating_sub(1).max(1)
    }

    /// At least a row: the smallest screen leaves the body one.
    fn half_page(&self) -> usize {
        (self.height / 2).max(1)
    }

    pub fn react(&mut self, event: &Event) -> Flow {
        match event {
            Event::Key(key) => self.key(key),
            Event::Mouse(mouse) => self.mouse(mouse),
            Event::Resize(..) => Flow::Redraw,
            _ => Flow::Stay,
        }
    }

    fn key(&mut self, key: &KeyEvent) -> Flow {
        // Windows reports releases as well; one press is one step.
        if key.kind == KeyEventKind::Release {
            return Flow::Stay;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let target = match key.code {
            KeyCode::Char('c') if control => return Flow::Leave,
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => return Flow::Leave,
            KeyCode::Char('u') if control => self.top.saturating_sub(self.half_page()),
            KeyCode::Char('d') if control => self.top.saturating_add(self.half_page()),
            KeyCode::Up | KeyCode::Char('k') => self.top.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.top.saturating_add(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.top.saturating_sub(self.page()),
            KeyCode::PageDown | KeyCode::Char(' ' | 'f') => self.top.saturating_add(self.page()),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => self.last_top(),
            _ => return Flow::Stay,
        };
        self.go(target)
    }

    fn mouse(&mut self, mouse: &MouseEvent) -> Flow {
        match mouse.kind {
            MouseEventKind::ScrollUp => self.go(self.top.saturating_sub(WHEEL)),
            MouseEventKind::ScrollDown => self.go(self.top.saturating_add(WHEEL)),
            _ => Flow::Stay,
        }
    }

    fn go(&mut self, top: usize) -> Flow {
        let top = top.min(self.last_top());
        if top == self.top {
            return Flow::Stay;
        }
        self.top = top;
        Flow::Redraw
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEventState;

    use super::*;

    fn press(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn control(c: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn wheel(kind: MouseEventKind) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// 50 rows of body in 10 rows of screen.
    fn tall() -> Viewport {
        let mut viewport = Viewport::default();
        viewport.fit(50, 10);
        viewport
    }

    #[test]
    fn every_quit_key_leaves() {
        for event in [
            press(KeyCode::Char('q')),
            press(KeyCode::Char('Q')),
            press(KeyCode::Esc),
            control('c'),
        ] {
            assert_eq!(tall().react(&event), Flow::Leave, "{event:?}");
        }
        // A plain `c` is not Ctrl-C.
        assert_eq!(tall().react(&press(KeyCode::Char('c'))), Flow::Stay);
    }

    #[test]
    fn lines_pages_and_ends() {
        let mut viewport = tall();
        assert_eq!(viewport.react(&press(KeyCode::Down)), Flow::Redraw);
        assert_eq!(viewport.react(&press(KeyCode::Char('j'))), Flow::Redraw);
        assert_eq!(viewport.top(), 2);
        viewport.react(&press(KeyCode::PageDown));
        assert_eq!(viewport.top(), 11);
        viewport.react(&control('d'));
        assert_eq!(viewport.top(), 16);
        viewport.react(&control('u'));
        viewport.react(&press(KeyCode::PageUp));
        assert_eq!(viewport.top(), 2);
        viewport.react(&press(KeyCode::Char('k')));
        assert_eq!(viewport.top(), 1);
        viewport.react(&press(KeyCode::End));
        assert_eq!(viewport.top(), 40);
        assert_eq!(viewport.position(), (41, 50, 50));
        viewport.react(&press(KeyCode::Home));
        assert_eq!(viewport.top(), 0);
        assert_eq!(viewport.position(), (1, 10, 50));
    }

    /// At 40 by 10 with every row of totals, the body has one row.
    #[test]
    fn every_scroll_key_moves_a_one_row_body() {
        let mut viewport = Viewport::default();
        viewport.fit(50, 1);
        for (event, top) in [
            (control('d'), 1),
            (press(KeyCode::PageDown), 2),
            (press(KeyCode::Down), 3),
            (control('u'), 2),
            (press(KeyCode::PageUp), 1),
            (press(KeyCode::Up), 0),
        ] {
            assert_eq!(viewport.react(&event), Flow::Redraw, "{event:?}");
            assert_eq!(viewport.top(), top, "{event:?}");
        }
    }

    #[test]
    fn scrolling_stops_at_both_ends_without_redrawing() {
        let mut viewport = tall();
        assert_eq!(viewport.react(&press(KeyCode::Up)), Flow::Stay);
        assert_eq!(viewport.react(&press(KeyCode::Home)), Flow::Stay);
        viewport.react(&press(KeyCode::End));
        assert_eq!(viewport.react(&press(KeyCode::Down)), Flow::Stay);
        assert_eq!(viewport.react(&press(KeyCode::PageDown)), Flow::Stay);
        assert_eq!(viewport.top(), 40);
    }

    #[test]
    fn a_body_that_fits_does_not_move() {
        let mut viewport = Viewport::default();
        viewport.fit(8, 10);
        assert!(!viewport.scrolls());
        for event in [press(KeyCode::Down), press(KeyCode::End), control('d')] {
            assert_eq!(viewport.react(&event), Flow::Stay, "{event:?}");
        }
        assert_eq!(viewport.top(), 0);
        assert_eq!(viewport.position(), (1, 8, 8));
    }

    #[test]
    fn the_mouse_wheel_moves_three_rows() {
        let mut viewport = tall();
        assert_eq!(
            viewport.react(&wheel(MouseEventKind::ScrollDown)),
            Flow::Redraw
        );
        assert_eq!(viewport.top(), 3);
        viewport.react(&wheel(MouseEventKind::ScrollUp));
        viewport.react(&wheel(MouseEventKind::ScrollUp));
        assert_eq!(viewport.top(), 0);
        let click = wheel(MouseEventKind::Down(crossterm::event::MouseButton::Left));
        assert_eq!(viewport.react(&click), Flow::Stay);
    }

    #[test]
    fn a_taller_screen_pulls_the_view_back_to_the_end_of_the_body() {
        let mut viewport = tall();
        viewport.react(&press(KeyCode::End));
        assert_eq!(viewport.react(&Event::Resize(80, 30)), Flow::Redraw);
        viewport.fit(50, 30);
        assert_eq!(viewport.top(), 20);
        viewport.fit(50, 60);
        assert_eq!(viewport.top(), 0);
        assert!(!viewport.scrolls());
    }

    #[test]
    fn a_key_release_is_not_a_second_press() {
        let mut viewport = tall();
        let release = Event::Key(KeyEvent {
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        });
        assert_eq!(viewport.react(&release), Flow::Stay);
        let down =
            KeyEvent::new_with_kind(KeyCode::Down, KeyModifiers::NONE, KeyEventKind::Release);
        assert_eq!(viewport.react(&Event::Key(down)), Flow::Stay);
        assert_eq!(viewport.top(), 0);
    }
}
