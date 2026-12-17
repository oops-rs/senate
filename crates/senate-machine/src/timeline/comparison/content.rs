//! Private replay of small, authorized fixtures. No production consumer, IPC,
//! durable cursor or accounting side effects. Content positions are physical
//! evidence, never Timeline sequence numbers or proof of delivery.
use super::*;
use crate::context::{self, AuthorizedTranscriptSource, ResolvedSessionSource};
use crate::timeline::content::{agy_step, directory, events};
use agentamer::transcript::{
    AgyFollow, ContentCursor, ContentPage, ContentRecord, Error, Kind, Limits, Transcript as Native,
};

pub(super) struct Shadow {
    source: Box<AuthorizedTranscriptSource>,
    live: ContentCursor,
    // Opt-in for agy: follow revisions of pending and recent steps, as a
    // Watch does, instead of a plain forward poll.
    follow: Option<AgyFollow>,
    fold: Reducer,
    cwd: Option<String>,
    /// Agy steps rechecked on each poll. Any width but two needs fresh cursors.
    pub agy_window: usize,
    pub items: BTreeMap<u64, TimelineItem>,
}

impl Shadow {
    fn resolve(f: &Fixture) -> Result<Box<AuthorizedTranscriptSource>, Error> {
        match context::resolve_authorized_source(f.home.path(), &f.session, None) {
            Ok(ResolvedSessionSource::Transcript(source)) => Ok(source),
            _ => Err(Error::InvalidSource),
        }
    }

    pub fn open(f: &Fixture) -> Result<Self, Error> {
        Ok(Self {
            source: Self::resolve(f)?,
            live: ContentCursor::default(),
            follow: None,
            fold: Reducer::default(),
            cwd: None,
            agy_window: 2,
            items: BTreeMap::new(),
        })
    }

    pub fn following(mut self) -> Self {
        self.follow = (self.source.identity.runtime == Runtime::Agy).then(AgyFollow::default);
        self
    }

    // Check the trusted registration again at every boundary, even when a
    // cursor could still be read by another incarnation of the same session.
    pub fn reader(&self, f: &Fixture) -> Result<Native, Error> {
        let current = Self::resolve(f)?;
        if current.identity != self.source.identity
            || !current
                .source_identity
                .same_file_inode(&self.source.source_identity)
        {
            return Err(Error::Reset);
        }
        Native::open(current.source.agy_step_window(self.agy_window))
    }

    fn check(&self, page: &ContentPage) -> Result<(), Error> {
        if page.next.session_id() != self.source.identity.native_session_id.as_deref() {
            return Err(Error::SessionMismatch);
        }
        Ok(())
    }

    // On a discontinuity discard the entire view including unresolved calls.
    // Rebuilding requires a new authorized source, never a cursor splice.
    pub fn refresh(&mut self, f: &Fixture, limits: Limits) -> Result<bool, Error> {
        let result = self.drain(f, limits);
        if matches!(
            result,
            Err(Error::Reset | Error::SessionMismatch | Error::InvalidSource)
        ) {
            self.live = ContentCursor::default();
            self.follow = self.follow.take().map(|_| AgyFollow::default());
            self.items.clear();
            self.fold = Reducer::default();
            self.cwd = None;
        }
        result
    }

    // Authorize once per refresh, as a Watch tick or search slice does.
    fn drain(&mut self, f: &Fixture, limits: Limits) -> Result<bool, Error> {
        let reader = self.reader(f)?;
        while let Some(follow) = &self.follow {
            let changes = reader
                .content()
                .reasoning_placeholders()
                .poll_agy(follow, None, limits)?;
            self.apply(&changes.records);
            self.follow = Some(changes.next);
            if !changes.more {
                return Ok(false);
            }
        }
        loop {
            let page = reader
                .content()
                .reasoning_placeholders()
                .poll(&self.live, limits)?;
            self.check(&page)?;
            self.apply(&page.records);
            self.live = page.next;
            if !page.more {
                return Ok(page.pending);
            }
        }
    }

    // A result on the newest page may complete a much earlier call. Rebuild
    // in source order, and retain only the latest page's forward continuation.
    pub fn reverse(f: &Fixture, limits: Limits) -> Result<Self, Error> {
        let mut view = Self::open(f)?;
        let latest = view
            .reader(f)?
            .content()
            .reasoning_placeholders()
            .latest(limits)?;
        view.check(&latest)?;
        view.live = latest.next;
        let mut earlier = latest.earlier;
        let mut pages = vec![latest.records];
        while let Some(edge) = earlier {
            let page = view
                .reader(f)?
                .content()
                .reasoning_placeholders()
                .before(&edge, limits)?;
            view.check(&page)?;
            pages.push(page.records);
            earlier = page.earlier;
        }
        for page in pages.into_iter().rev() {
            view.apply(&page);
        }
        Ok(view)
    }

    // An explicit Claude leaf is a separate experiment from today's
    // non-sidechain Timeline. Never infer that leaf from time or file order.
    pub fn branch(f: &Fixture, leaf: &str) -> Result<Vec<TimelineItem>, Error> {
        let mut view = Self::open(f)?;
        let mut rows = HashMap::new();
        let mut cursor = ContentCursor::default();
        loop {
            let limits = Limits {
                records: 1,
                ..Default::default()
            };
            let page = view
                .reader(f)?
                .content()
                .reasoning_placeholders()
                .poll(&cursor, limits)?;
            view.check(&page)?;
            if let Some(first) = page.records.first()
                && !first.event.sidechain
                && let Some(id) = first.event.native_id.clone()
                && rows.insert(id, page.records).is_some()
            {
                return Err(Error::Unsupported);
            }
            cursor = page.next;
            if !page.more {
                break;
            }
        }
        let mut branch = Vec::new();
        let mut next = Some(leaf.to_owned());
        while let Some(id) = next {
            let row = rows.remove(&id).ok_or(Error::Unsupported)?;
            next = row[0].event.parent_id.clone();
            branch.push(row);
        }
        for row in branch.into_iter().rev() {
            view.apply(&row);
        }
        Ok(view.items.into_values().collect())
    }

    fn apply(&mut self, records: &[ContentRecord]) {
        let runtime = self.source.identity.runtime;
        for row in records.chunk_by(|a, b| a.event.position == b.event.position) {
            let first = &row[0];
            // As the Timeline does: Codex shows a selected child file.
            if first.event.sidechain && runtime != Runtime::Codex {
                continue;
            }
            if runtime == Runtime::Agy {
                for item in agy_step(row).expect("fixture step index") {
                    self.items.insert(item.seq, item);
                }
                continue;
            }
            // Claude cwd applies to all blocks on one line. Codex cwd is
            // inherited from the most recent session header or turn context.
            if runtime == Runtime::Claude
                || matches!(
                    first.event.kind,
                    Kind::SessionStarted | Kind::SessionResumed | Kind::Metadata
                )
            {
                let cwd = directory(first);
                if runtime == Runtime::Claude || cwd.is_some() {
                    self.cwd = cwd;
                }
            }
            for r in row {
                let ts = r.event.timestamp.as_deref().and_then(|v| v.parse().ok());
                // A placeholder keeps the reasoning slot, as the Timeline's
                // native item does. Agentamer 0.3.2 supplies no text for it.
                let placeholder = (r.event.kind == Kind::Reasoning).then(|| {
                    Event::Item(TimelineKind::Reasoning {
                        text: String::new(),
                    })
                });
                for event in placeholder
                    .into_iter()
                    .chain(events(runtime, r, self.cwd.as_deref()))
                {
                    if let Some(change) = self.fold.apply(event, ts) {
                        self.items.insert(change.item.seq, change.item);
                    }
                }
            }
        }
    }

    pub fn page(&self, direction: TimelineDirection, cursor: Option<u64>, limit: usize) -> Page {
        let mut page = Page::default();
        if direction == TimelineDirection::Tail {
            let mut turns = TurnAccumulator::default();
            for item in self.items.values() {
                turns.push(item, Some("alex"));
            }
            page.turns = turns.finish();
        }
        let mut bytes = 0;
        let fits = |item: &&TimelineItem| {
            bytes += wire_size(item);
            bytes <= FRAME_BUDGET
        };
        let eligible = self.items.values().filter(|item| match direction {
            TimelineDirection::Tail => true,
            TimelineDirection::Before => Some(item.seq) < cursor,
            TimelineDirection::After => Some(item.seq) > cursor,
        });
        page.items = if direction == TimelineDirection::After {
            eligible.take(limit).take_while(fits).cloned().collect()
        } else {
            let mut items: Vec<_> = eligible
                .rev()
                .take(limit)
                .take_while(fits)
                .cloned()
                .collect();
            items.reverse();
            items
        };
        let lo = page.items.first().map(|i| i.seq).or(cursor);
        let hi = page.items.last().map(|i| i.seq).or(cursor);
        page.has_older = self
            .items
            .keys()
            .next()
            .zip(lo)
            .is_some_and(|(a, b)| *a < b);
        page.has_newer = self
            .items
            .keys()
            .next_back()
            .zip(hi)
            .is_some_and(|(a, b)| *a > b);
        page
    }
}
