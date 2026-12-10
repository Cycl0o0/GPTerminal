//! Everything the user sees goes through this crate: one-shot output,
//! prompts, the inline REPLs and the full-screen interfaces all draw from the
//! same roles, glyphs and components, so they look like one program.
//!
//! Styled text is `ratatui` text everywhere. A [`Theme`] decides what a
//! [`Role`] looks like; the printer and the full-screen interfaces only ever
//! ask for roles, never for colours.

pub mod ansi;
pub mod components;
pub mod diff;
pub mod highlight;
pub mod layout;
pub mod markdown;
pub mod style;
pub mod term;
pub mod units;

pub use diff::FileDiff;
pub use markdown::MarkdownStream;
pub use style::{Caps, ColorLevel, Glyphs, Role, Theme};
#[cfg(any(test, feature = "test-util"))]
pub use term::Capture;
pub use term::{ColorChoice, Dismissed, Printer, Term};
