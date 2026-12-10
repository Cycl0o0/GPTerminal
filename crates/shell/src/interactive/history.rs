//! The line editor's view of the engine's history, so that Up, Ctrl-R and
//! the suggestions show the list the `history` builtin shows, with
//! `HISTCONTROL` and `HISTFILE` applied in one place.

use reedline::{
    CommandLineSearch, History, HistoryItem, HistoryItemId, HistorySessionId, ReedlineError,
    ReedlineErrorVariants, SearchDirection, SearchQuery,
};
use tokio::runtime::Handle;

use crate::engine::{HistoryEntry, HistoryFilter, HistoryQuery, SharedEngine};

pub(crate) struct EngineHistory {
    runtime: Handle,
    engine: SharedEngine,
}

impl EngineHistory {
    pub(crate) fn new(runtime: Handle, engine: SharedEngine) -> EngineHistory {
        EngineHistory { runtime, engine }
    }
}

fn failed(message: &'static str) -> ReedlineError {
    ReedlineError(ReedlineErrorVariants::OtherHistoryError(message))
}

fn item(entry: HistoryEntry) -> HistoryItem {
    let mut item = HistoryItem::from_command_line(entry.line);
    item.id = Some(HistoryItemId(entry.id));
    item
}

fn query(search: SearchQuery) -> HistoryQuery {
    let backward = matches!(search.direction, SearchDirection::Backward);
    // The editor names the end it starts from `start`; the engine wants the
    // bounds by position in the list.
    let (after, before) = if backward {
        (search.end_id, search.start_id)
    } else {
        (search.start_id, search.end_id)
    };
    HistoryQuery {
        backward,
        after: after.map(|id| id.0),
        before: before.map(|id| id.0),
        limit: search.limit,
        filter: search.filter.command_line.map(|filter| match filter {
            CommandLineSearch::Exact(text) => HistoryFilter::Exact(text),
            CommandLineSearch::Substring(text) => HistoryFilter::Contains(text),
            CommandLineSearch::Prefix(text) => HistoryFilter::Prefix(text),
        }),
    }
}

impl History for EngineHistory {
    /// The loop adds lines itself, after `HISTCONTROL` has had its say.
    fn save(&mut self, item: HistoryItem) -> reedline::Result<HistoryItem> {
        Ok(item)
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.runtime
            .block_on(self.engine.lock())
            .history_entry(id.0)
            .map(item)
            .ok_or_else(|| failed("no such history entry"))
    }

    fn count(&self, search: SearchQuery) -> reedline::Result<i64> {
        Ok(i64::try_from(self.search(search)?.len()).unwrap_or(i64::MAX))
    }

    fn search(&self, search: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        let engine = self.runtime.block_on(self.engine.lock());
        Ok(engine
            .search_history(query(search))
            .into_iter()
            .map(item)
            .collect())
    }

    /// Entries are immutable once the engine has them.
    fn update(
        &mut self,
        _id: HistoryItemId,
        _updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> reedline::Result<()> {
        Ok(())
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.runtime
            .block_on(self.engine.lock())
            .clear_history()
            .map_err(|_| failed("the history could not be cleared"))
    }

    fn delete(&mut self, id: HistoryItemId) -> reedline::Result<()> {
        self.runtime
            .block_on(self.engine.lock())
            .delete_history_entry(id.0)
            .map_err(|_| failed("the history entry could not be deleted"))
    }

    fn sync(&mut self) -> std::io::Result<()> {
        self.runtime
            .block_on(self.engine.lock())
            .save_history()
            .map_err(std::io::Error::other)
    }

    fn session(&self) -> Option<HistorySessionId> {
        None
    }
}

#[cfg(test)]
mod tests {
    use reedline::SearchFilter;

    use super::*;

    #[test]
    fn a_backward_search_swaps_the_bounds() {
        let mut search = SearchQuery::everything(SearchDirection::Backward, None);
        search.start_id = Some(HistoryItemId(9));
        search.end_id = Some(HistoryItemId(2));
        search.limit = Some(1);
        search.filter =
            SearchFilter::from_text_search(CommandLineSearch::Prefix(String::from("git")), None);
        assert_eq!(
            query(search),
            HistoryQuery {
                backward: true,
                after: Some(2),
                before: Some(9),
                limit: Some(1),
                filter: Some(HistoryFilter::Prefix(String::from("git"))),
            }
        );
    }

    #[test]
    fn a_forward_search_keeps_them() {
        let mut search = SearchQuery::everything(SearchDirection::Forward, None);
        search.start_id = Some(HistoryItemId(2));
        search.end_id = Some(HistoryItemId(9));
        let query = query(search);
        assert!(!query.backward);
        assert_eq!((query.after, query.before), (Some(2), Some(9)));
    }
}
