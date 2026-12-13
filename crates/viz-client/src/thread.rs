//! Committed history and content reads for one watched thread.
use std::collections::HashMap;

use viz_protocol::{Entry, EntryAnchor, EntryData, EntryId, EntryPage, ThreadId, UsageCost};
use viz_transcript::Transcript;

use crate::{SessionId, session::WatchRequest};

/// Identity of a read, including the stream whose rows it may update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read<T> {
    pub(crate) session: SessionId,
    pub(crate) watch: WatchRequest,
    sequence: u64,
    /// Page anchor or entry and requested revision.
    pub(crate) target: T,
}

/// Reads bound to the current target and installed watch.
#[derive(Debug)]
pub struct Reads<'a> {
    pub(crate) stream: Option<(SessionId, WatchRequest)>,
    pub(crate) ingestion: &'a mut Ingestion,
}

/// A content request for one entry revision.
pub type Hydration = Read<(EntryId, u64)>;

impl<T> Read<T> {
    pub(crate) fn current(&self, reads: &Reads<'_>) -> bool {
        reads.stream == Some((self.session, self.watch))
    }
}

impl Read<EntryAnchor> {
    /// Fetch the issued page with the view's size limit.
    ///
    /// # Errors
    ///
    /// Returns the transport or server rejection.
    pub async fn fetch(
        self,
        client: crate::Client,
        limit: Option<u16>,
    ) -> crate::Result<EntryPage> {
        client
            .request(&viz_protocol::ListEntries {
                thread: self.watch.thread,
                anchor: self.target,
                limit,
            })
            .await
    }
}

/// Facts about newly committed rows.
#[derive(Debug, Default)]
pub struct Committed {
    /// A new prompt was folded.
    pub prompt_committed: bool,
    /// Latest answer after an answer-bearing change.
    pub last_answer: Option<String>,
    /// Latest cost reported by a newly completed run.
    pub cost: Option<UsageCost>,
}

/// A centered page stages revisions in its own fold until it arrives.
#[derive(Debug, Clone)]
struct Page {
    read: Read<EntryAnchor>,
    centered: Option<Box<Transcript>>,
}

/// The open transcript and reads issued against its live stream.
#[derive(Debug, Default, Clone)]
pub(crate) struct Ingestion {
    /// Committed rows and the uncommitted ACP tail.
    pub(crate) transcript: Transcript,
    page: Option<Page>,
    older: Vec<Entry>,
    pub(crate) hydrations: HashMap<EntryId, Hydration>,
    sequence: u64,
}

/// How to display earlier history.
#[derive(Debug)]
pub enum Paging<'a> {
    /// Prepend once after collecting the entire scrollback.
    Scrollback,
    /// Extend the visible window immediately.
    Viewport(Option<&'a mut Transcript>),
}

/// Destination updated by an admitted page.
#[derive(Debug)]
pub enum Installed {
    /// Accepted an older page.
    Earlier,
    /// Extended the search window up to this forward cursor.
    Later(Option<EntryId>),
    /// A new search window and its forward cursor.
    Around(EntryId, Box<Transcript>, Option<EntryId>),
}

impl Ingestion {
    /// Replace the stream and abandon its reads.
    pub(crate) fn baseline(
        &mut self,
        page: &EntryPage,
        tail: Option<&viz_protocol::LiveTurn>,
    ) -> Committed {
        let full = self.transcript.committed_full_rev.wrapping_add(1);
        let live = self.transcript.live_rev.wrapping_add(1);
        self.cancel_reads();
        self.transcript = Transcript::default();
        self.transcript.before = page.before;
        let facts = self.append(&page.entries);
        self.transcript.sync_acp(tail);
        self.transcript.committed_full_rev = full;
        self.transcript.live_rev = live;
        facts
    }

    /// Fold watch rows and stage replacements in detached windows.
    pub(crate) fn append(&mut self, entries: &[Entry]) -> Committed {
        let mut facts = Committed::default();
        for entry in entries {
            if self.transcript.has_entry(entry.id) {
                continue;
            }
            if matches!(entry.data, EntryData::Prompt { .. }) {
                facts.prompt_committed = true;
            }
            if let EntryData::Run(end) = &entry.data
                && let Some(cost) = end.usage.as_ref().and_then(|usage| usage.cost.clone())
            {
                facts.cost = Some(cost);
            }
        }
        self.transcript.append(entries);
        if entries.iter().any(|entry| {
            matches!(&entry.data, EntryData::Run(end) if end.answer.is_some())
                || matches!(
                    &entry.data,
                    EntryData::Transcript(row) if matches!(row.body, viz_protocol::Body::Text(_))
                )
        }) {
            facts.last_answer = self.transcript.last_answer().map(str::to_owned);
        }
        if let Some(window) = self.page.as_mut().and_then(|page| page.centered.as_mut()) {
            window.revise(entries);
        }
        facts
    }

    /// Current viewport demand.
    #[must_use]
    pub fn pending(&self) -> Option<EntryAnchor> {
        self.page.as_ref().map(|page| page.read.target)
    }

    /// Abandon all reads when losing or replacing the stream.
    pub(crate) fn cancel_reads(&mut self) {
        self.page = None;
        self.older.clear();
        self.hydrations.clear();
    }
}

impl Reads<'_> {
    pub(crate) fn begin_read<T>(&mut self, thread: ThreadId, target: T) -> Option<Read<T>> {
        let (session, watch) = self.stream.filter(|(_, watch)| watch.thread == thread)?;
        self.ingestion.sequence += 1;
        Some(Read {
            session,
            watch,
            sequence: self.ingestion.sequence,
            target,
        })
    }

    /// Abandon the viewport read.
    pub fn cancel_page(&mut self) {
        self.ingestion.page = None;
    }

    /// Issue a page read, replacing any different outstanding demand.
    pub fn request_page(
        &mut self,
        thread: ThreadId,
        anchor: EntryAnchor,
    ) -> Option<Read<EntryAnchor>> {
        if self.ingestion.pending() == Some(anchor) || anchor == EntryAnchor::Latest {
            return None;
        }
        let read = self.begin_read(thread, anchor)?;
        self.ingestion.page = Some(Page {
            read,
            centered: matches!(anchor, EntryAnchor::Around { .. }).then(Box::default),
        });
        Some(read)
    }

    /// Consume a matching reply once, folding into the visible or new window.
    pub fn page(
        &mut self,
        read: Read<EntryAnchor>,
        reply: crate::Result<EntryPage>,
        paging: Paging<'_>,
    ) -> Option<crate::Result<Installed>> {
        if !read.current(self) || self.ingestion.page.as_ref()?.read != read {
            return None;
        }
        let pending = self.ingestion.page.take()?;
        let mut page = match reply {
            Ok(page) => page,
            Err(error) => return Some(Err(error)),
        };
        Some(Ok(match read.target {
            EntryAnchor::Before { entry } => {
                page.before = page.before.filter(|cursor| *cursor != entry);
                let transcript = &mut self.ingestion.transcript;
                match paging {
                    Paging::Viewport(window) => window.unwrap_or(transcript).prepend(&page),
                    Paging::Scrollback => {
                        let older = &mut self.ingestion.older;
                        transcript.before = page.before;
                        if page.before.is_some() {
                            older.extend(page.entries.into_iter().rev());
                        } else {
                            page.entries.extend(older.drain(..).rev());
                            transcript.prepend(&page);
                        }
                    }
                }
                Installed::Earlier
            }
            EntryAnchor::Around { entry } => {
                let mut transcript = pending.centered?;
                transcript.before = page.before;
                transcript.append(&page.entries);
                Installed::Around(entry, transcript, page.after)
            }
            EntryAnchor::After { .. } => {
                let Paging::Viewport(Some(window)) = paging else {
                    return None;
                };
                window.append(&page.entries);
                Installed::Later(page.after)
            }
            EntryAnchor::Latest => return None,
        }))
    }

    /// Claim a single download for the visible revision.
    pub fn request_entry(
        &mut self,
        thread: ThreadId,
        entry: EntryId,
        window: Option<&Transcript>,
    ) -> Option<Hydration> {
        let revision = window
            .unwrap_or(&self.ingestion.transcript)
            .entry_revision(entry)?;
        if self
            .ingestion
            .hydrations
            .get(&entry)
            .is_some_and(|read| read.current(self) && read.target.1 == revision)
        {
            return None;
        }
        let read = self.begin_read(thread, (entry, revision))?;
        self.ingestion.hydrations.insert(entry, read);
        Some(read)
    }

    /// Consume a download once, including errors and preview-only reads.
    pub fn finish_entry(
        &mut self,
        read: Hydration,
        window: Option<&mut Transcript>,
        data: Option<(u64, EntryData)>,
    ) -> Option<Committed> {
        let entry = read.target.0;
        if !read.current(self) || self.ingestion.hydrations.get(&entry) != Some(&read) {
            return None;
        }
        self.ingestion.hydrations.remove(&entry);
        let mut facts = Committed::default();
        if let Some((rev, data)) = data
            && read.target.1 == rev
        {
            if let Some(window) = window {
                window.apply_hydration(entry, rev, data.clone());
            }
            if self.ingestion.transcript.apply_hydration(entry, rev, data) {
                facts.last_answer = self.ingestion.transcript.last_answer().map(str::to_owned);
            }
        }
        Some(facts)
    }
}
