//! What one collector window reads besides its own range: older history, for
//! late replies and edited messages, and threads it chooses to read again.
//!
//! Neither read counts toward the window's coverage.  Their import scopes are
//! not linked to the window's history scope, only changed records reach the
//! store, and a page the parser or the store rejects is counted and passed
//! over.  Both page by message time, never by a Slack cursor: an expired
//! cursor would hold the whole lane.

use std::{future::Future, time::Duration};

use archive_adapters::{
    LATE_THREAD_LOOKBACK_SECONDS, LateThreadCandidate, PgStore, SCOPE_KIND_OLDER_HISTORY,
    SCOPE_KIND_REVISIT_DONE, SCOPE_KIND_REVISIT_REPLIES, THREAD_FAILURE_PARSE,
    THREAD_FAILURE_PASSING, THREAD_FAILURE_SOURCE, THREAD_FAILURE_STORE_REJECTED,
    ThreadAttemptOutcome,
};
use archive_core::{
    ArchiveError, ImportScope, ImportScopeLink, ImportSourcePageState, IngestPage,
    MessageReactions, SlackTs, SourceKind,
};
use archive_sources::{
    ImportBatch, ImportMapping, ImportParser, ImportProvenance, ImportStore,
    MAX_HISTORY_PAGE_LIMIT, PendingWindow, SlackSource, SourceError, SourcePage, SourceRequest,
    SourceRequestKind, StoreError, changed_records_page, history_thread_activity,
    page_message_timestamps, page_reactions, page_ts_bounds,
};
use uuid::Uuid;

use crate::{CheckpointState, CliError, load_checkpoint};

/// Most pages the older-history read takes for one observation window, over
/// all its turns.  Pages come newest first; a channel with more has its oldest
/// part skipped and the log says so.
const OLDER_HISTORY_MAX_PAGES: u64 = 30;
/// A backfill window only queues parents with late replies, and reads as far
/// as that read went before edits were stored.
const BACKFILL_OLDER_HISTORY_MAX_PAGES: u64 = 3;
/// The one page every other observation window reads: this many of the newest
/// messages before it.
const NEWEST_PARENTS_PAGE_LIMIT: u32 = 200;

/// How far a window reads the history before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OlderRead {
    /// One page of the newest messages, to queue parents with new replies.
    /// Observation windows that do not read back further.
    NewestParents,
    /// Back to the lookback, storing edited and missing messages as well.
    Whole,
    /// A backfill window: parents with late replies only.
    Backfill,
}

impl OlderRead {
    pub(crate) fn of(window: &PendingWindow, channel_id: Uuid) -> Self {
        if !window.is_observation() {
            Self::Backfill
        } else if window.reads_older(channel_id) {
            Self::Whole
        } else {
            Self::NewestParents
        }
    }

    fn page_limit(self) -> u32 {
        match self {
            Self::NewestParents => NEWEST_PARENTS_PAGE_LIMIT,
            Self::Whole | Self::Backfill => MAX_HISTORY_PAGE_LIMIT,
        }
    }

    fn max_pages(self) -> u64 {
        match self {
            Self::NewestParents => 1,
            Self::Whole => OLDER_HISTORY_MAX_PAGES,
            Self::Backfill => BACKFILL_OLDER_HISTORY_MAX_PAGES,
        }
    }
}

/// A safety bound on one window's re-read threads.
const MAX_REVISIT_THREADS_PER_WINDOW: u32 = 5_000;
const REVISIT_REPLIES_PAGE_LIMIT: u32 = 200;
const MAX_REVISIT_PAGES_PER_THREAD: u32 = 20;

/// A thread that is not wholly stored in this many re-reads stops holding its
/// channel in the recovery selection.
const MAX_RECOVERY_THREAD_FAILURES: i64 = 3;

/// A request that fails for a passing reason ends the turn.  After this many
/// in a row, or turns cut off during it, the thread is passed over.
const MAX_PASSING_FAILURES: i64 = 3;

/// Longest single wait these reads accept when the shared Slack budget defers
/// a request.  A longer deferral ends the turn with the rate-limit error.
const MAX_WAIT_SECONDS: u64 = 10;
/// Most time one turn's extra reads spend waiting in total.  The collector's
/// turn deadline is 90 seconds, so this leaves room for the rest of the turn.
const MAX_TOTAL_WAIT_SECONDS: u64 = 30;

const EMPTY_PAGE: &[u8] = br#"{"ok":true,"messages":[]}"#;

/// Waiting on the shared Slack budget, bounded over one turn.
#[derive(Debug, Default)]
pub(crate) struct DeferralBudget {
    pub(crate) waits: u32,
    waited_seconds: u64,
}

impl DeferralBudget {
    /// Fetch one page, waiting out short deferrals and repeating the same
    /// request.
    pub(crate) async fn fetch<S, W, Fut>(
        &mut self,
        source: &mut S,
        request: &SourceRequest,
        wait: &mut W,
    ) -> Result<SourcePage, SourceError>
    where
        S: SlackSource,
        W: FnMut(Duration) -> Fut,
        Fut: Future<Output = ()>,
    {
        loop {
            match source.fetch_page(request.clone()).await {
                Err(SourceError::RateLimited {
                    retry_after_seconds,
                }) => {
                    // Zero would retry at once and spin; wait at least a second.
                    let seconds = retry_after_seconds.max(1);
                    if seconds > MAX_WAIT_SECONDS
                        || self.waited_seconds + seconds > MAX_TOTAL_WAIT_SECONDS
                    {
                        return Err(SourceError::RateLimited {
                            retry_after_seconds,
                        });
                    }
                    self.waited_seconds += seconds;
                    self.waits += 1;
                    wait(Duration::from_secs(seconds)).await;
                }
                result => return result,
            }
        }
    }
}

/// What one window shares with its extra reads.
pub(crate) struct ExtraReads<'a> {
    pub(crate) store: &'a PgStore,
    pub(crate) parser: &'a ImportParser,
    pub(crate) mapping: &'a ImportMapping,
    pub(crate) workspace_id: Uuid,
    pub(crate) channel_id: Uuid,
    pub(crate) window: &'a PendingWindow,
}

/// Counts for the operator log.  No IDs, timestamps or text.
#[derive(Debug, Default)]
struct Changes {
    newer: u64,
    missing: u64,
    files_changed: u64,
    applied: u64,
    held: u64,
    uncertain: u64,
    rejected_pages: u64,
}

struct PageCommit {
    scope: ImportScope,
    source_name: &'static str,
    /// Where this page was asked to start, to tell pages of one scope apart.
    requested: Option<String>,
    next: Option<String>,
    link: Option<ImportScopeLink>,
    source_limited: bool,
    /// Of every message on the page as read, changed or not.
    reactions: Vec<MessageReactions>,
}

impl ExtraReads<'_> {
    fn parse(&self, payload: &[u8], source_name: &str) -> Result<ImportBatch, ArchiveError> {
        let provenance = ImportProvenance::new(
            source_name,
            chrono::Utc::now().to_rfc3339(),
            SourceKind::History,
        )?;
        self.parser
            .parse(payload, self.mapping, SourceKind::History, provenance)
    }

    async fn commit<St: ImportStore>(
        &self,
        import_store: &mut St,
        commit: &PageCommit,
        batch: ImportBatch,
    ) -> Result<archive_sources::ImportCommitOutcome, StoreError> {
        let metadata = batch.metadata(self.mapping)?;
        let page = IngestPage {
            workspace_id: self.workspace_id,
            channel_id: self.channel_id,
            checkpoint_key: commit.scope.scope_key.clone(),
            next_cursor: commit.next.clone(),
            events: batch.events,
        };
        page.validate()?;
        import_store
            .commit_page(
                page,
                metadata,
                commit.scope.clone(),
                ImportSourcePageState {
                    enumeration_complete: commit.next.is_none(),
                    source_limited: commit.source_limited,
                    source_cursor: commit.requested.clone(),
                    thread_parents: None,
                    reactions: commit.reactions.clone(),
                },
                commit.link.clone(),
            )
            .await
    }

    /// The records of `payload` that differ from what is stored in a way a
    /// re-read keeps, as a page.
    /// `Err(())` when the payload is not a message page.
    async fn changed_records(
        &self,
        payload: &[u8],
        changes: &mut Changes,
    ) -> Result<Result<Option<Vec<u8>>, ()>, CliError> {
        let Some(timestamps) = page_message_timestamps(payload) else {
            return Ok(Err(()));
        };
        let stored = self
            .store
            .stored_messages(self.workspace_id, self.channel_id, &timestamps)
            .await
            .map_err(CliError::Archive)?;
        let Some(changed) = changed_records_page(payload, &stored) else {
            return Ok(Err(()));
        };
        changes.newer += changed.newer;
        changes.missing += changed.missing;
        changes.files_changed += changed.files_changed;
        Ok(Ok((changed.newer
            + changed.missing
            + changed.files_changed
            > 0)
        .then_some(changed.payload)))
    }

    /// For a re-read thread, record that part of it was not stored.  This is
    /// written before the position advances.
    async fn note_unstored(
        &self,
        thread: Option<&ImportScope>,
        code: &'static str,
    ) -> Result<(), CliError> {
        match thread {
            Some(scope) => self
                .store
                .record_import_thread_failure(
                    self.workspace_id,
                    self.channel_id,
                    scope.clone(),
                    code,
                )
                .await
                .map_err(CliError::Archive),
            None => Ok(()),
        }
    }

    /// Store the changed records of `payload`, and advance the scope's
    /// position.  With `payload` absent, only the position
    /// advances.  A page the parser or store rejects still advances it.
    /// `thread` is the re-read thread's scope.
    async fn commit_changes<St: ImportStore>(
        &self,
        import_store: &mut St,
        commit: PageCommit,
        payload: Option<&[u8]>,
        thread: Option<&ImportScope>,
        changes: &mut Changes,
    ) -> Result<(), CliError> {
        let changed = match payload {
            Some(payload) => match self.changed_records(payload, changes).await? {
                Ok(changed) => changed,
                Err(()) => {
                    println!("slack-import: reread page rejected code=invalid_response");
                    changes.rejected_pages += 1;
                    self.note_unstored(thread, THREAD_FAILURE_PARSE).await?;
                    None
                }
            },
            None => None,
        };
        if let Some(changed) = changed {
            match self.parse(&changed, commit.source_name) {
                Ok(batch) => {
                    let held = batch.report.coverage.records_held;
                    for shape in &batch.report.held_shapes {
                        println!("slack-import: reread held_record {shape}");
                    }
                    if held > 0 {
                        self.note_unstored(thread, THREAD_FAILURE_PARSE).await?;
                    }
                    match self.commit(import_store, &commit, batch).await {
                        Ok(outcome) => {
                            changes.held += held;
                            changes.applied += outcome.ingest.applied;
                            changes.uncertain += outcome.ingest.uncertain;
                            return Ok(());
                        }
                        Err(StoreError::Archive(ArchiveError::InvalidInput(code)))
                            if code != "collector_target_mismatch" =>
                        {
                            println!("slack-import: reread page rejected code={code}");
                            changes.rejected_pages += 1;
                            self.note_unstored(thread, THREAD_FAILURE_STORE_REJECTED)
                                .await?;
                        }
                        Err(error) => return Err(map_store_error(error)),
                    }
                }
                Err(_) => {
                    println!("slack-import: reread page rejected code=parse_failure");
                    changes.rejected_pages += 1;
                    self.note_unstored(thread, THREAD_FAILURE_PARSE).await?;
                }
            }
        }
        let empty = self
            .parse(EMPTY_PAGE, commit.source_name)
            .map_err(CliError::Parse)?;
        self.commit(import_store, &commit, empty)
            .await
            .map(|_| ())
            .map_err(map_store_error)
    }

    fn request(&self, kind: SourceRequestKind, limit: u32) -> SourceRequest {
        SourceRequest {
            team_id: self.mapping.team_id.clone(),
            channel_id: self.mapping.slack_channel_id.clone(),
            kind,
            cursor: None,
            limit,
        }
    }

    fn scope(
        &self,
        scope_key: String,
        kind: &str,
        oldest: Option<SlackTs>,
        latest: Option<SlackTs>,
        root_ts: Option<SlackTs>,
    ) -> Result<ImportScope, CliError> {
        ImportScope::new(
            scope_key,
            self.mapping.team_id.clone(),
            self.mapping.slack_channel_id.clone(),
            kind,
            oldest,
            latest,
            root_ts,
        )
        .map_err(CliError::Archive)
    }

    /// Where a continued read resumes: `None` once the scope is finished,
    /// `Some(None)` at the start.
    async fn position(&self, scope_key: &str) -> Result<Option<Option<SlackTs>>, CliError> {
        let checkpoint =
            load_checkpoint(self.store, self.workspace_id, self.channel_id, scope_key).await?;
        Ok(match checkpoint.state {
            CheckpointState::Complete | CheckpointState::Unavailable => None,
            CheckpointState::Active => Some(
                checkpoint
                    .next_cursor
                    .as_deref()
                    .map(SlackTs::parse)
                    .transpose()
                    .map_err(CliError::Archive)?,
            ),
        })
    }

    /// Once per window, read the history before it, as far as `depth` goes and
    /// no further than the lookback.  Parents with replies ahead of the store
    /// are queued as roots of this window.  Resumes at the page after the last
    /// one committed.
    pub(crate) async fn read_older_history<S, St, W, Fut>(
        &self,
        source: &mut S,
        import_store: &mut St,
        window_history_scope: &ImportScope,
        depth: OlderRead,
        budget: &mut DeferralBudget,
        wait: &mut W,
    ) -> Result<(), CliError>
    where
        S: SlackSource,
        St: ImportStore,
        W: FnMut(Duration) -> Fut,
        Fut: Future<Output = ()>,
    {
        let oldest = self.window.oldest().clone();
        let floor_micros = oldest
            .micros()
            .saturating_sub(LATE_THREAD_LOOKBACK_SECONDS * 1_000_000)
            .max(0);
        let floor = SlackTs::parse(&format!(
            "{}.{:06}",
            floor_micros / 1_000_000,
            floor_micros % 1_000_000
        ))
        .map_err(CliError::Archive)?;
        let key = self.window.older_history_scope_key();
        let Some(mut before) = self.position(&key).await? else {
            return Ok(());
        };
        let scope = self.scope(
            key.clone(),
            SCOPE_KIND_OLDER_HISTORY,
            Some(floor.clone()),
            Some(oldest.clone()),
            None,
        )?;
        let mut pages_total = self
            .store
            .import_scope_page_count(self.workspace_id, self.channel_id, &key)
            .await
            .map_err(CliError::Archive)?;
        let (mut pages, mut parents, mut queued) = (0_u32, 0_usize, 0_u32);
        let mut truncated = false;
        let mut changes = Changes::default();
        let max_pages = depth.max_pages();
        let store_changes = depth == OlderRead::Whole;
        let result = loop {
            let latest = before.clone().unwrap_or_else(|| oldest.clone());
            let request = self.request(
                SourceRequestKind::History {
                    oldest: Some(floor.clone()),
                    latest: Some(latest.clone()),
                    inclusive: false,
                },
                depth.page_limit(),
            );
            let readable = match budget.fetch(source, &request, wait).await {
                Ok(page) => history_thread_activity(&page.payload).map(|threads| (page, threads)),
                Err(error) if ReadFailure::of(&error) == ReadFailure::Unusable => None,
                Err(error) => break Err(CliError::Slack(error)),
            };
            // A response that cannot be read would fail the same way on every
            // turn, so this window's older history ends here.
            let Some((page, threads)) = readable else {
                println!("slack-import: reread page rejected code=invalid_response");
                changes.rejected_pages += 1;
                truncated = true;
                let commit = PageCommit {
                    scope: scope.clone(),
                    source_name: "slack:conversations.history",
                    requested: before.as_ref().map(|ts| ts.as_str().to_owned()),
                    next: None,
                    link: None,
                    source_limited: false,
                    reactions: Vec::new(),
                };
                break self
                    .commit_changes(import_store, commit, None, None, &mut changes)
                    .await;
            };
            let candidates: Vec<LateThreadCandidate> = threads
                .into_iter()
                .filter_map(|thread| {
                    Some(LateThreadCandidate {
                        root: SlackTs::parse(&thread.ts).ok()?,
                        reply_count: thread.reply_count,
                        latest_reply: thread
                            .latest_reply
                            .as_deref()
                            .and_then(|value| SlackTs::parse(value).ok()),
                    })
                })
                .collect();
            parents += candidates.len();
            queued += self
                .store
                .register_late_thread_roots(
                    self.workspace_id,
                    self.channel_id,
                    window_history_scope,
                    &candidates,
                )
                .await
                .map_err(CliError::Archive)?;
            pages += 1;
            pages_total += 1;
            let mut next = None;
            if !page.enumeration_complete {
                match page_ts_bounds(&page.payload) {
                    Some((low, _)) if low < latest && pages_total < max_pages => {
                        next = Some(low);
                    }
                    _ => truncated = true,
                }
            }
            let commit = PageCommit {
                scope: scope.clone(),
                source_name: "slack:conversations.history",
                requested: before.as_ref().map(|ts| ts.as_str().to_owned()),
                next: next.as_ref().map(|ts| ts.as_str().to_owned()),
                link: None,
                source_limited: page.source_limited,
                reactions: page_reactions(&page.payload),
            };
            let payload = store_changes.then_some(page.payload.as_slice());
            if let Err(error) = self
                .commit_changes(import_store, commit, payload, None, &mut changes)
                .await
            {
                break Err(error);
            }
            match next {
                Some(next) => before = Some(next),
                None => break Ok(()),
            }
        };
        if depth == OlderRead::NewestParents {
            // Stopping after this page is the intent, so nothing is truncated.
            println!(
                "slack-import: newest parent scan pages={pages} parents={parents} queued={queued} waits={} rejected_pages={}",
                budget.waits, changes.rejected_pages
            );
        } else {
            println!(
                "slack-import: late reply scan pages={pages} parents={parents} queued={queued} truncated={truncated} waits={} newer={} missing={} applied={} held={} uncertain={} rejected_pages={} files_changed={}",
                budget.waits,
                changes.newer,
                changes.missing,
                changes.applied,
                changes.held,
                changes.uncertain,
                changes.rejected_pages,
                changes.files_changed
            );
        }
        result
    }

    /// Read the chosen threads again, whole, and store what changed.  A thread
    /// that cannot be read is skipped until the next window.
    pub(crate) async fn revisit_threads<S, St, W, Fut>(
        &self,
        source: &mut S,
        import_store: &mut St,
        window_history_scope: &ImportScope,
        budget: &mut DeferralBudget,
        wait: &mut W,
    ) -> Result<(), CliError>
    where
        S: SlackSource,
        St: ImportStore,
        W: FnMut(Duration) -> Fut,
        Fut: Future<Output = ()>,
    {
        let older_history_key = self.window.older_history_scope_key();
        let selection = self
            .store
            .select_revisit_thread_roots(
                self.workspace_id,
                self.channel_id,
                &window_history_scope.scope_key,
                &older_history_key,
                self.window.latest(),
                MAX_REVISIT_THREADS_PER_WINDOW,
            )
            .await
            .map_err(CliError::Archive)?;
        let chosen = selection.roots.len();
        let (mut read, mut unavailable, mut capped) = (0_u32, 0_u32, 0_u32);
        let mut changes = Changes::default();
        let mut result = Ok(());
        for root in selection.roots {
            match self
                .revisit_thread(
                    source,
                    import_store,
                    &older_history_key,
                    root,
                    &mut changes,
                    budget,
                    wait,
                )
                .await
            {
                Ok(ThreadRead::Whole) => read += 1,
                Ok(ThreadRead::Capped) => {
                    read += 1;
                    capped += 1;
                }
                Ok(ThreadRead::Skipped) => unavailable += 1,
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        // Until one window has re-read everything chosen, the channel keeps
        // the wider recovery selection.  A thread skipped for a passing
        // failure keeps it too, so a later window tries that thread again.
        let mut recovery_done = false;
        if result.is_ok() && selection.recovery && !selection.truncated {
            let retry = self
                .store
                .revisit_has_retryable_skip(
                    self.workspace_id,
                    self.channel_id,
                    &older_history_key,
                    MAX_RECOVERY_THREAD_FAILURES,
                )
                .await
                .map_err(CliError::Archive)?;
            if !retry {
                result = self.mark_revisit_done(import_store, &mut changes).await;
                recovery_done = result.is_ok();
            }
        }
        if chosen > 0 {
            println!(
                "slack-import: reply revisit threads={chosen} read={read} unavailable={unavailable} capped={capped} truncated={} recovery={} recovery_done={recovery_done} waits={} newer={} missing={} applied={} held={} uncertain={} rejected_pages={} files_changed={}",
                selection.truncated,
                selection.recovery,
                budget.waits,
                changes.newer,
                changes.missing,
                changes.applied,
                changes.held,
                changes.uncertain,
                changes.rejected_pages,
                changes.files_changed
            );
        }
        result
    }

    /// Pass over one thread until the next window.
    async fn pass_over(&self, scope: ImportScope, reason: &'static str) -> Result<(), CliError> {
        self.store
            .mark_import_thread_skipped(self.workspace_id, self.channel_id, scope, reason)
            .await
            .map_err(CliError::Archive)
    }

    /// Errors that concern the turn or the whole channel, and passing failures
    /// not yet given up on, are returned; the next turn reads the same thread.
    #[allow(clippy::too_many_arguments)]
    async fn revisit_thread<S, St, W, Fut>(
        &self,
        source: &mut S,
        import_store: &mut St,
        older_history_key: &str,
        root: SlackTs,
        changes: &mut Changes,
        budget: &mut DeferralBudget,
        wait: &mut W,
    ) -> Result<ThreadRead, CliError>
    where
        S: SlackSource,
        St: ImportStore,
        W: FnMut(Duration) -> Fut,
        Fut: Future<Output = ()>,
    {
        let key = self.window.revisit_replies_scope_key(&root);
        let scope = self.scope(
            key.clone(),
            SCOPE_KIND_REVISIT_REPLIES,
            None,
            None,
            Some(root.clone()),
        )?;
        // The link keeps finished threads out of the next turn's selection.  It
        // hangs under the older-history scope, not the window's coverage.
        let link = ImportScopeLink::new(older_history_key.to_owned()).map_err(CliError::Archive)?;
        self.store
            .ensure_import_scope_link(
                self.workspace_id,
                self.channel_id,
                scope.clone(),
                link.clone(),
            )
            .await
            .map_err(CliError::Archive)?;
        let Some(mut after) = self.position(&key).await? else {
            return Ok(ThreadRead::Whole);
        };
        for page_number in 1..=MAX_REVISIT_PAGES_PER_THREAD {
            let failed = self
                .store
                .open_import_thread_attempts(self.workspace_id, self.channel_id, &key)
                .await
                .map_err(CliError::Archive)?;
            if failed >= MAX_PASSING_FAILURES {
                // Its turn was cut off during the request too often.
                self.pass_over(scope, THREAD_FAILURE_SOURCE).await?;
                return Ok(ThreadRead::Skipped);
            }
            let request = self.request(
                SourceRequestKind::Replies {
                    thread_ts: root.clone(),
                    oldest: after.clone(),
                    latest: None,
                    inclusive: false,
                },
                REVISIT_REPLIES_PAGE_LIMIT,
            );
            // A marker that outlives the request if the turn is cut off.
            let attempt = self
                .store
                .begin_import_thread_attempt(self.workspace_id, self.channel_id, scope.clone())
                .await
                .map_err(CliError::Archive)?;
            let result = budget.fetch(source, &request, wait).await;
            let outcome = match &result {
                Err(error) if ReadFailure::of(error) == ReadFailure::Passing => {
                    ThreadAttemptOutcome::Failed(THREAD_FAILURE_PASSING)
                }
                _ => ThreadAttemptOutcome::Settled,
            };
            self.store
                .finish_import_thread_attempt(
                    self.workspace_id,
                    self.channel_id,
                    scope.clone(),
                    attempt,
                    outcome,
                )
                .await
                .map_err(CliError::Archive)?;
            let page = match result {
                Ok(page) => page,
                Err(error) => {
                    let reason = match ReadFailure::of(&error) {
                        ReadFailure::Turn => return Err(CliError::Slack(error)),
                        ReadFailure::Passing if failed + 1 < MAX_PASSING_FAILURES => {
                            return Err(CliError::Slack(error));
                        }
                        ReadFailure::ThreadGone => "thread_not_found",
                        ReadFailure::Unusable => THREAD_FAILURE_PARSE,
                        ReadFailure::Passing | ReadFailure::Thread => THREAD_FAILURE_SOURCE,
                    };
                    self.pass_over(scope, reason).await?;
                    return Ok(ThreadRead::Skipped);
                }
            };
            let mut next = None;
            if !page.enumeration_complete && page_number < MAX_REVISIT_PAGES_PER_THREAD {
                // Replies come oldest first, with the parent on each page.
                next = page_ts_bounds(&page.payload)
                    .map(|(_, high)| high)
                    .filter(|high| high > after.as_ref().unwrap_or(&root));
            }
            let at_limit = !page.enumeration_complete && next.is_none();
            let commit = PageCommit {
                scope: scope.clone(),
                source_name: "slack:conversations.replies",
                requested: after.as_ref().map(|ts| ts.as_str().to_owned()),
                next: next.as_ref().map(|ts| ts.as_str().to_owned()),
                link: Some(link.clone()),
                source_limited: page.source_limited,
                reactions: page_reactions(&page.payload),
            };
            self.commit_changes(
                import_store,
                commit,
                Some(&page.payload),
                Some(&scope),
                changes,
            )
            .await?;
            match next {
                Some(next) => after = Some(next),
                None if at_limit && page_number == MAX_REVISIT_PAGES_PER_THREAD => {
                    return Ok(ThreadRead::Capped);
                }
                None => break,
            }
        }
        Ok(ThreadRead::Whole)
    }

    async fn mark_revisit_done<St: ImportStore>(
        &self,
        import_store: &mut St,
        changes: &mut Changes,
    ) -> Result<(), CliError> {
        let commit = PageCommit {
            scope: self.scope(
                self.window.revisit_done_scope_key(),
                SCOPE_KIND_REVISIT_DONE,
                None,
                None,
                None,
            )?,
            source_name: "slack:conversations.replies",
            requested: None,
            next: None,
            link: None,
            source_limited: false,
            reactions: Vec::new(),
        };
        self.commit_changes(import_store, commit, None, None, changes)
            .await
    }
}

/// How one thread's re-read ended.
enum ThreadRead {
    Whole,
    /// The page limit was reached with replies still unread.
    Capped,
    Skipped,
}

/// What a failed read request says about the thread being read.
#[derive(Debug, PartialEq, Eq)]
enum ReadFailure {
    /// Not about the one thread: the turn ends.
    Turn,
    /// Likely to pass: the turn ends, and only repeats pass the thread over.
    Passing,
    ThreadGone,
    /// A response that cannot be read.
    Unusable,
    /// Anything else about this thread.
    Thread,
}

impl ReadFailure {
    fn of(error: &SourceError) -> Self {
        match error {
            SourceError::RateLimited { .. }
            | SourceError::MidStreamFailure
            | SourceError::InvalidAuth
            | SourceError::MissingScope
            | SourceError::WorkspaceMismatch
            | SourceError::ChannelNotAllowed => Self::Turn,
            SourceError::Timeout | SourceError::TransportFailure | SourceError::ApiFailure => {
                Self::Passing
            }
            SourceError::HttpFailure { status } if *status >= 500 => Self::Passing,
            SourceError::ApiError(
                "fatal_error" | "internal_error" | "request_timeout" | "service_unavailable",
            ) => Self::Passing,
            SourceError::ThreadNotFound => Self::ThreadGone,
            SourceError::InvalidResponse
            | SourceError::InvalidPage
            | SourceError::InputTooLarge
            | SourceError::RecordLimitExceeded => Self::Unusable,
            _ => Self::Thread,
        }
    }
}

fn map_store_error(error: StoreError) -> CliError {
    match error {
        StoreError::Archive(error) => CliError::Archive(error),
        StoreError::TransactionFailed => CliError::Database,
    }
}

#[cfg(test)]
mod tests {
    use archive_sources::{MockReply, MockSlackSource};

    use super::*;

    fn request(cursor: Option<&str>) -> SourceRequest {
        SourceRequest {
            team_id: "T_SYN".to_owned(),
            channel_id: "C_SYN".to_owned(),
            kind: SourceRequestKind::History {
                oldest: None,
                latest: None,
                inclusive: false,
            },
            cursor: cursor.map(str::to_owned),
            limit: 10,
        }
    }

    /// Waits only record how long the budget asked for, so no time passes.
    async fn fetch_all(
        source: &mut MockSlackSource,
        budget: &mut DeferralBudget,
    ) -> (Result<SourcePage, SourceError>, Vec<u64>) {
        let mut waited = Vec::new();
        let result = budget
            .fetch(source, &request(None), &mut |duration: Duration| {
                waited.push(duration.as_secs());
                std::future::ready(())
            })
            .await;
        (result, waited)
    }

    fn page() -> MockReply {
        MockReply::page(None, EMPTY_PAGE.to_vec(), None)
    }

    #[tokio::test]
    async fn a_short_deferral_is_waited_out_and_the_request_repeated() {
        let mut source = MockSlackSource::new([MockReply::rate_limited(5), page()]);
        let mut budget = DeferralBudget::default();
        let (result, waited) = fetch_all(&mut source, &mut budget).await;
        assert!(result.is_ok());
        assert_eq!((budget.waits, waited), (1, vec![5]));
        assert_eq!(source.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_long_deferral_is_returned_without_waiting() {
        let mut source = MockSlackSource::new([MockReply::rate_limited(11)]);
        let (result, waited) = fetch_all(&mut source, &mut DeferralBudget::default()).await;
        assert_eq!(
            result.unwrap_err(),
            SourceError::RateLimited {
                retry_after_seconds: 11
            }
        );
        assert!(waited.is_empty());
        assert_eq!(source.requests().len(), 1);
    }

    #[tokio::test]
    async fn the_total_wait_is_bounded_over_a_turn() {
        let mut source = MockSlackSource::new((0..5).map(|_| MockReply::rate_limited(10)));
        let mut budget = DeferralBudget::default();
        let (result, waited) = fetch_all(&mut source, &mut budget).await;
        assert!(matches!(result, Err(SourceError::RateLimited { .. })));
        assert_eq!(waited, vec![10, 10, 10]);
        assert_eq!(source.requests().len(), 4);
    }

    #[tokio::test]
    async fn a_zero_second_deferral_waits_one_second() {
        let mut source = MockSlackSource::new([MockReply::rate_limited(0), page()]);
        let (result, waited) = fetch_all(&mut source, &mut DeferralBudget::default()).await;
        assert!(result.is_ok());
        assert_eq!(waited, vec![1]);
    }

    #[tokio::test]
    async fn other_errors_are_returned_at_once() {
        let mut source = MockSlackSource::new([MockReply::mid_stream_failure()]);
        let (result, waited) = fetch_all(&mut source, &mut DeferralBudget::default()).await;
        assert_eq!(result.unwrap_err(), SourceError::MidStreamFailure);
        assert!(waited.is_empty());
    }

    #[test]
    fn read_failures_are_sorted_by_what_they_say_about_the_thread() {
        let cases = [
            (
                SourceError::RateLimited {
                    retry_after_seconds: 1,
                },
                ReadFailure::Turn,
            ),
            (SourceError::MidStreamFailure, ReadFailure::Turn),
            (SourceError::InvalidAuth, ReadFailure::Turn),
            (SourceError::ChannelNotAllowed, ReadFailure::Turn),
            (SourceError::Timeout, ReadFailure::Passing),
            (SourceError::TransportFailure, ReadFailure::Passing),
            (
                SourceError::HttpFailure { status: 503 },
                ReadFailure::Passing,
            ),
            (
                SourceError::ApiError("internal_error"),
                ReadFailure::Passing,
            ),
            (SourceError::ApiFailure, ReadFailure::Passing),
            (
                SourceError::HttpFailure { status: 404 },
                ReadFailure::Thread,
            ),
            (SourceError::ApiError("accesslimited"), ReadFailure::Thread),
            (SourceError::ThreadNotFound, ReadFailure::ThreadGone),
            (SourceError::InvalidResponse, ReadFailure::Unusable),
            (SourceError::InvalidPage, ReadFailure::Unusable),
        ];
        for (error, expected) in cases {
            assert_eq!(ReadFailure::of(&error), expected, "{error:?}");
        }
    }
}
