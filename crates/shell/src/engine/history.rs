//! The engine's history list, which `history`, `fc`, `HISTFILE` and
//! `HISTCONTROL` work on. The line editor reads the same list, so recall,
//! search and suggestions agree with the builtins.

use brush_core::history::{CommandLineFilter, Direction, Query};

use super::{Engine, EngineError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistoryEntry {
    pub id: i64,
    pub line: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HistoryFilter {
    Exact(String),
    Contains(String),
    Prefix(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HistoryQuery {
    /// Newest first.
    pub backward: bool,
    /// Only entries after this id.
    pub after: Option<i64>,
    /// Only entries before this id.
    pub before: Option<i64>,
    pub limit: Option<i64>,
    pub filter: Option<HistoryFilter>,
}

impl Engine {
    /// Adds a typed line, subject to `HISTCONTROL`.
    pub(crate) fn add_history(&mut self, line: &str) -> Result<(), EngineError> {
        Ok(self.shell.add_to_history(line)?)
    }

    /// Appends the entries not yet on disk to `HISTFILE`.
    pub(crate) fn save_history(&mut self) -> Result<(), EngineError> {
        Ok(self.shell.save_history()?)
    }

    pub(crate) fn history_entry(&self, id: i64) -> Option<HistoryEntry> {
        let item = self.shell.history()?.get_by_id(id).ok()??;
        Some(HistoryEntry {
            id: item.id,
            line: item.command_line.clone(),
        })
    }

    pub(crate) fn search_history(&self, query: HistoryQuery) -> Vec<HistoryEntry> {
        let Some(history) = self.shell.history() else {
            return Vec::new();
        };
        let query = Query {
            direction: if query.backward {
                Direction::Backward
            } else {
                Direction::Forward
            },
            not_at_or_before_id: query.after,
            not_at_or_after_id: query.before,
            max_items: query.limit,
            command_line_filter: query.filter.map(|filter| match filter {
                HistoryFilter::Exact(text) => CommandLineFilter::Exact(text),
                HistoryFilter::Contains(text) => CommandLineFilter::Contains(text),
                HistoryFilter::Prefix(text) => CommandLineFilter::Prefix(text),
            }),
            ..Query::default()
        };
        match history.search(query) {
            Ok(items) => items
                .map(|item| HistoryEntry {
                    id: item.id,
                    line: item.command_line.clone(),
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    pub(crate) fn clear_history(&mut self) -> Result<(), EngineError> {
        match self.shell.history_mut() {
            Some(history) => Ok(history.clear()?),
            None => Ok(()),
        }
    }

    pub(crate) fn delete_history_entry(&mut self, id: i64) -> Result<(), EngineError> {
        match self.shell.history_mut() {
            Some(history) => Ok(history.delete_item_by_id(id)?),
            None => Ok(()),
        }
    }
}
