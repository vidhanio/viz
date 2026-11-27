//! Correlation and scoped data for interactive query results.

use viz_protocol::{
    EntryPage, FileSearchMatch, Harness, HarnessOptions, HarnessOptionsResult, ListEntries,
    SearchFiles, SearchHit, SearchThreads,
};

use super::{AsyncSlot, Ticket};

/// A user request for data that may complete after the client changes scope.
#[derive(Debug, Clone)]
pub enum Query {
    History(ListEntries),
    Files(SearchFiles),
    Threads(SearchThreads),
    Harnesses,
    Options(HarnessOptions),
}

/// A reply to one query kind. The ticket in the reply event identifies which
/// invocation may update state.
#[derive(Debug)]
pub enum QueryResult {
    History(ListEntries, Result<EntryPage, String>),
    Files(Result<Vec<FileSearchMatch>, String>),
    Threads(Result<Vec<SearchHit>, String>),
    Harnesses(Result<Vec<Harness>, String>),
    Options(HarnessOptions, Result<HarnessOptionsResult, String>),
}

/// The active query of each kind and its most recent result.
#[derive(Debug, Default)]
pub struct Queries {
    pub history: AsyncSlot<EntryPage>,
    pub files: AsyncSlot<Vec<FileSearchMatch>>,
    pub threads: AsyncSlot<Vec<SearchHit>>,
    pub harnesses: AsyncSlot<Vec<Harness>>,
    pub options: AsyncSlot<HarnessOptionsResult>,
}

impl Queries {
    pub(super) fn begin(&mut self, query: &Query, ticket: Ticket) {
        match query {
            Query::History(_) => self.history = AsyncSlot::Loading(ticket),
            Query::Files(_) => self.files = AsyncSlot::Loading(ticket),
            Query::Threads(_) => self.threads = AsyncSlot::Loading(ticket),
            Query::Harnesses => self.harnesses = AsyncSlot::Loading(ticket),
            Query::Options(_) => self.options = AsyncSlot::Loading(ticket),
        }
    }

    pub(super) fn finish(&mut self, ticket: Ticket, result: &QueryResult) -> bool {
        fn accept<T: Clone>(
            slot: &mut AsyncSlot<T>,
            ticket: Ticket,
            result: &Result<T, String>,
        ) -> bool {
            if slot.ticket() != Some(ticket) {
                return false;
            }
            *slot = match result {
                Ok(value) => AsyncSlot::Ready(value.clone()),
                Err(error) => AsyncSlot::Error(error.clone()),
            };
            true
        }
        match result {
            QueryResult::History(_, result) => accept(&mut self.history, ticket, result),
            QueryResult::Files(result) => accept(&mut self.files, ticket, result),
            QueryResult::Threads(result) => accept(&mut self.threads, ticket, result),
            QueryResult::Harnesses(result) => accept(&mut self.harnesses, ticket, result),
            QueryResult::Options(_, result) => accept(&mut self.options, ticket, result),
        }
    }

    pub(super) fn change_thread(&mut self) {
        self.history = AsyncSlot::Idle;
        self.files = AsyncSlot::Idle;
    }
}
