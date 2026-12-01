//! Who was mentioned, and whether they answered in the thread.
//!
//! Every signed-in member of the workspace gets the same numbers, counted over
//! all collected channels, including private channels the viewer is not in
//! (operator decision 2026-11-30, `docs/mention-stats.md`).  For such a channel
//! the response carries its name only: no message ID, no channel ID and, as for
//! every channel here, no message text.
//!
//! SQL only narrows the rows.  The mention grammar and the counting are in Rust,
//! the grammar being the one the browser renders with.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use archive_core::{
    ArchiveError, AuthContext,
    mentions::{group_mentions, is_slack_user_id, mention_user_ids},
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::store::{PgStore, map_db_error};

/// Longest period one request may count.
pub const MENTION_MAX_RANGE_DAYS: i64 = 1_830;
/// Most unanswered mentions listed for one person, newest first.
pub const MENTION_UNREPLIED_LIMIT: usize = 200;
const TREND_WEEKS: i64 = 12;
const TREND_MAX_WEEKS: i64 = 53;

const SECOND: i64 = 1_000_000;
const DAY: i64 = 86_400 * SECOND;
const WEEK: i64 = 7 * DAY;
/// Weeks start on Monday 00:00 in Japan.
const JST: i64 = 9 * 3_600 * SECOND;
/// 1970-01-01 was a Thursday: three days after a Monday.
const EPOCH_AFTER_MONDAY: i64 = 3 * DAY;

/// Messages a person (or a bot) wrote.  Slack's own notices, such as joining a
/// channel or setting its topic, name people without addressing them.
const COUNTED_SUBTYPES: [&str; 5] = [
    "thread_broadcast",
    "reply_broadcast",
    "me_message",
    "file_share",
    "bot_message",
];

/// `from` (included) to `to` (excluded), in microseconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MentionPeriod {
    from: i64,
    to: i64,
}

impl MentionPeriod {
    pub fn new(from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Self, ArchiveError> {
        let (from, to) = (from.timestamp_micros(), to.timestamp_micros());
        // The upper bound keeps every later calculation far from overflow.
        if from < 0 || to <= from || to - from > MENTION_MAX_RANGE_DAYS * DAY || to > 1 << 52 {
            return Err(ArchiveError::InvalidInput("invalid_mention_period"));
        }
        Ok(Self { from, to })
    }

    fn contains(&self, micros: i64) -> bool {
        (self.from..self.to).contains(&micros)
    }

    /// The weeks the trend shows: the 12 weeks up to the end of the period, or
    /// the whole period when it is longer, at most 53.
    fn trend_weeks(&self) -> (i64, i64) {
        let last = week_start(self.to - 1);
        let first = week_start(self.from)
            .min(last - (TREND_WEEKS - 1) * WEEK)
            .max(last - (TREND_MAX_WEEKS - 1) * WEEK);
        (first, last)
    }
}

/// Monday 00:00 JST of the week that contains `micros`.
fn week_start(micros: i64) -> i64 {
    micros - (micros + JST + EPOCH_AFTER_MONDAY).rem_euclid(WEEK)
}

fn rfc3339(micros: i64) -> String {
    DateTime::<Utc>::from_timestamp_micros(micros)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// The Japanese calendar date of an instant.
fn jst_date(micros: i64) -> String {
    DateTime::<Utc>::from_timestamp_micros(micros + JST)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct MentionCounts {
    pub received: u64,
    pub replied: u64,
    pub unreplied: u64,
    /// Median time from the mention to the person's first post in its thread.
    pub reply_seconds_median: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MentionPerson {
    pub user_id: String,
    pub name: Option<String>,
    #[serde(flatten)]
    pub counts: MentionCounts,
    /// `@channel`, `@here` and `@everyone` posts in the channels the person is
    /// in now.  `None` when no membership is stored for the person.
    pub broadcast: Option<u64>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct MentionTotals {
    pub received: u64,
    pub replied: u64,
    pub unreplied: u64,
    /// Messages, not recipients.
    pub broadcast_messages: u64,
    pub user_group_messages: u64,
    /// Individual mentions sent by bots.  They are counted nowhere else.
    pub from_bots: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct MentionOverview {
    pub from: String,
    pub to: String,
    /// The viewer's own Slack user ID.
    pub me: Option<String>,
    pub people: Vec<MentionPerson>,
    pub totals: MentionTotals,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MentionWeek {
    /// The Monday, as a Japanese calendar date.
    pub week_start: String,
    pub received: u64,
    pub replied: u64,
    pub unreplied: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MentionChannel {
    pub name: String,
    pub kind: String,
    /// Whether the viewer can read this channel.
    pub member: bool,
    pub received: u64,
    pub replied: u64,
    pub unreplied: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct UnrepliedMention {
    pub posted_at: String,
    pub channel_name: String,
    pub channel_kind: String,
    pub member: bool,
    pub sender_name: Option<String>,
    /// Both are present only when the viewer can read the channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<Uuid>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MentionDetail {
    pub from: String,
    pub to: String,
    pub user_id: String,
    pub name: Option<String>,
    pub summary: MentionCounts,
    pub weeks: Vec<MentionWeek>,
    pub channels: Vec<MentionChannel>,
    pub unreplied_total: u64,
    pub unreplied: Vec<UnrepliedMention>,
}

struct ChannelFacts {
    name: String,
    kind: String,
    member: bool,
}

/// A stored message that may mention someone.
struct Candidate {
    id: Uuid,
    channel_id: Uuid,
    micros: i64,
    /// The thread an answer goes to: the message's own for a top-level one.
    root_ts: String,
    author: String,
    subtype: Option<String>,
    text: String,
}

#[derive(Default)]
struct Account {
    name: Option<String>,
    bot: bool,
}

/// One person mentioned by one message.
struct Mention<'a> {
    message: &'a Candidate,
    target: String,
    /// Time to the target's first later post in the thread.
    reply_after: Option<i64>,
}

#[derive(Default)]
struct Counted<'a> {
    mentions: Vec<Mention<'a>>,
    from_bots: u64,
    /// `(channel, sender)` of every broadcast a person sent.
    broadcasts: Vec<(Uuid, &'a str)>,
    user_group_messages: u64,
}

/// The posts of each `(channel, thread, author)`, oldest first.
type ThreadPosts = HashMap<(Uuid, String, String), Vec<i64>>;

fn counted_subtype(subtype: Option<&str>) -> bool {
    subtype.is_none_or(|subtype| COUNTED_SUBTYPES.contains(&subtype))
}

fn is_bot(accounts: &HashMap<String, Account>, id: &str) -> bool {
    // Authors that are not users (bots and apps) have `B…` or `A…` IDs.
    !id.starts_with(['U', 'W'])
        || id == "USLACKBOT"
        || accounts.get(id).is_some_and(|account| account.bot)
}

/// Applies the counting rules to messages that are all inside the wanted range.
/// `only` restricts the individual mentions to one person.
fn count<'a>(
    messages: &'a [Candidate],
    accounts: &HashMap<String, Account>,
    posts: &ThreadPosts,
    only: Option<&str>,
) -> Counted<'a> {
    let mut counted = Counted::default();
    for message in messages {
        if !counted_subtype(message.subtype.as_deref()) {
            continue;
        }
        let from_bot =
            message.subtype.as_deref() == Some("bot_message") || is_bot(accounts, &message.author);
        // Each person once per message.
        for target in mention_user_ids(&message.text) {
            if only.is_some_and(|only| only != target)
                || target == message.author
                || is_bot(accounts, &target)
            {
                continue;
            }
            if from_bot {
                counted.from_bots += 1;
                continue;
            }
            let key = (message.channel_id, message.root_ts.clone(), target);
            let reply_after = posts.get(&key).and_then(|times| {
                let next = times.partition_point(|time| *time <= message.micros);
                times.get(next).map(|time| time - message.micros)
            });
            counted.mentions.push(Mention {
                message,
                target: key.2,
                reply_after,
            });
        }
        if !from_bot {
            let groups = group_mentions(&message.text);
            if groups.broadcast {
                counted
                    .broadcasts
                    .push((message.channel_id, &message.author));
            }
            counted.user_group_messages += u64::from(groups.user_group);
        }
    }
    counted
}

fn summarize<'a, 'b: 'a>(mentions: impl IntoIterator<Item = &'a Mention<'b>>) -> MentionCounts {
    let mut counts = MentionCounts::default();
    let mut delays = Vec::new();
    for mention in mentions {
        counts.received += 1;
        match mention.reply_after {
            Some(delay) => delays.push(delay),
            None => counts.unreplied += 1,
        }
    }
    counts.replied = delays.len() as u64;
    delays.sort_unstable();
    counts.reply_seconds_median = delays.get(delays.len() / 2).map(|upper| {
        let lower = delays[(delays.len() - 1) / 2];
        (lower + (upper - lower) / 2) / SECOND
    });
    counts
}

impl PgStore {
    /// One row per person who was mentioned in the period, plus the viewer.
    pub async fn mention_overview(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        period: MentionPeriod,
    ) -> Result<MentionOverview, ArchiveError> {
        self.workspace_access(auth, workspace_id).await?;
        let channels = self.mention_channels(auth, workspace_id).await?;
        let channel_ids: Vec<Uuid> = channels.keys().copied().collect();
        let messages = self
            .mention_candidates(workspace_id, &channel_ids, period.from, period.to, None)
            .await?;
        let me = self.viewer_slack_user_id(auth, workspace_id).await?;
        let mut ids = referenced_ids(&messages);
        ids.extend(me.clone());
        let accounts = self.mention_accounts(workspace_id, &ids).await?;
        let posts = self
            .mention_thread_posts(workspace_id, &messages, None)
            .await?;
        let counted = count(&messages, &accounts, &posts, None);

        let mut by_person: BTreeMap<&str, Vec<&Mention<'_>>> = BTreeMap::new();
        for mention in &counted.mentions {
            by_person.entry(&mention.target).or_default().push(mention);
        }
        if let Some(me) = me.as_deref().filter(|me| !is_bot(&accounts, me)) {
            by_person.entry(me).or_default();
        }
        let people_ids: Vec<String> = by_person.keys().map(|id| (*id).to_owned()).collect();
        let memberships = self.mention_memberships(workspace_id, &people_ids).await?;
        // Broadcasts per channel, and per sender so that nobody receives their own.
        let mut broadcasts: HashMap<Uuid, u64> = HashMap::new();
        let mut own: HashMap<(Uuid, &str), u64> = HashMap::new();
        for (channel, sender) in &counted.broadcasts {
            *broadcasts.entry(*channel).or_default() += 1;
            *own.entry((*channel, sender)).or_default() += 1;
        }
        let mut people: Vec<MentionPerson> = by_person
            .into_iter()
            .map(|(id, mentions)| MentionPerson {
                user_id: id.to_owned(),
                name: accounts.get(id).and_then(|account| account.name.clone()),
                counts: summarize(mentions.iter().copied()),
                broadcast: memberships.get(id).map(|active| {
                    active
                        .iter()
                        .map(|channel| {
                            broadcasts.get(channel).copied().unwrap_or(0)
                                - own.get(&(*channel, id)).copied().unwrap_or(0)
                        })
                        .sum()
                }),
            })
            .collect();
        people.sort_by(|a, b| {
            (b.counts.received, b.counts.unreplied)
                .cmp(&(a.counts.received, a.counts.unreplied))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
        let all = summarize(&counted.mentions);
        Ok(MentionOverview {
            from: rfc3339(period.from),
            to: rfc3339(period.to),
            me,
            people,
            totals: MentionTotals {
                received: all.received,
                replied: all.replied,
                unreplied: all.unreplied,
                broadcast_messages: counted.broadcasts.len() as u64,
                user_group_messages: counted.user_group_messages,
                from_bots: counted.from_bots,
            },
        })
    }

    /// One person's weekly trend, channels and unanswered mentions.  A bot has
    /// no such page.
    pub async fn mention_detail(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
        user_id: &str,
        period: MentionPeriod,
    ) -> Result<MentionDetail, ArchiveError> {
        if !is_slack_user_id(user_id) {
            return Err(ArchiveError::InvalidInput("invalid_mention_user"));
        }
        self.workspace_access(auth, workspace_id).await?;
        let channels = self.mention_channels(auth, workspace_id).await?;
        let channel_ids: Vec<Uuid> = channels.keys().copied().collect();
        let (first_week, last_week) = period.trend_weeks();
        let messages = self
            .mention_candidates(
                workspace_id,
                &channel_ids,
                period.from.min(first_week),
                period.to,
                Some(user_id),
            )
            .await?;
        let mut ids = referenced_ids(&messages);
        ids.insert(user_id.to_owned());
        let accounts = self.mention_accounts(workspace_id, &ids).await?;
        if is_bot(&accounts, user_id) {
            return Err(ArchiveError::NotFound);
        }
        let posts = self
            .mention_thread_posts(workspace_id, &messages, Some(user_id))
            .await?;
        let counted = count(&messages, &accounts, &posts, Some(user_id));
        let in_period: Vec<&Mention<'_>> = counted
            .mentions
            .iter()
            .filter(|mention| period.contains(mention.message.micros))
            .collect();

        let mut weeks = Vec::new();
        let mut start = first_week;
        while start <= last_week {
            let week = summarize(
                counted
                    .mentions
                    .iter()
                    .filter(|mention| (start..start + WEEK).contains(&mention.message.micros)),
            );
            weeks.push(MentionWeek {
                week_start: jst_date(start),
                received: week.received,
                replied: week.replied,
                unreplied: week.unreplied,
            });
            start += WEEK;
        }

        let mut by_channel: BTreeMap<Uuid, Vec<&Mention<'_>>> = BTreeMap::new();
        for mention in &in_period {
            by_channel
                .entry(mention.message.channel_id)
                .or_default()
                .push(mention);
        }
        let mut channel_rows: Vec<MentionChannel> = by_channel
            .into_iter()
            .filter_map(|(id, mentions)| {
                let facts = channels.get(&id)?;
                let counts = summarize(mentions);
                Some(MentionChannel {
                    name: facts.name.clone(),
                    kind: facts.kind.clone(),
                    member: facts.member,
                    received: counts.received,
                    replied: counts.replied,
                    unreplied: counts.unreplied,
                })
            })
            .collect();
        channel_rows.sort_by(|a, b| {
            b.received
                .cmp(&a.received)
                .then_with(|| a.name.cmp(&b.name))
        });

        let mut waiting: Vec<&Mention<'_>> = in_period
            .iter()
            .copied()
            .filter(|mention| mention.reply_after.is_none())
            .collect();
        waiting
            .sort_by_key(|mention| std::cmp::Reverse((mention.message.micros, mention.message.id)));
        let unreplied_total = waiting.len() as u64;
        let unreplied = waiting
            .into_iter()
            .take(MENTION_UNREPLIED_LIMIT)
            .filter_map(|mention| {
                let facts = channels.get(&mention.message.channel_id)?;
                Some(UnrepliedMention {
                    posted_at: rfc3339(mention.message.micros),
                    channel_name: facts.name.clone(),
                    channel_kind: facts.kind.clone(),
                    member: facts.member,
                    sender_name: accounts
                        .get(&mention.message.author)
                        .and_then(|account| account.name.clone()),
                    channel_id: facts.member.then_some(mention.message.channel_id),
                    message_id: facts.member.then_some(mention.message.id),
                })
            })
            .collect();

        Ok(MentionDetail {
            from: rfc3339(period.from),
            to: rfc3339(period.to),
            user_id: user_id.to_owned(),
            name: accounts
                .get(user_id)
                .and_then(|account| account.name.clone()),
            summary: summarize(in_period),
            weeks,
            channels: channel_rows,
            unreplied_total,
            unreplied,
        })
    }

    /// Every collected channel of the workspace, with whether the viewer is in
    /// it.  The membership rule is the one the channel list uses.
    async fn mention_channels(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
    ) -> Result<HashMap<Uuid, ChannelFacts>, ArchiveError> {
        let rows = sqlx::query(
            "SELECT c.id, c.name, c.kind, EXISTS (
                 SELECT 1
                 FROM principals p
                 JOIN slack_identity_links sil ON sil.principal_id = p.id AND sil.workspace_id = c.workspace_id AND sil.verified_at IS NOT NULL
                 JOIN memberships mem ON mem.workspace_id = c.workspace_id AND mem.channel_id = c.id AND mem.slack_user_id = sil.slack_user_id
                 JOIN slack_users smem ON smem.workspace_id = mem.workspace_id AND smem.slack_user_id = mem.slack_user_id AND smem.deleted = false
                 WHERE p.id = $2 AND p.status = 'enabled' AND mem.state = 'active' AND mem.fresh_until > now()
               ) AS member
             FROM channels c
             JOIN workspaces w ON w.id = c.workspace_id AND w.state = 'enabled'
             JOIN collection_targets ct ON ct.workspace_id = c.workspace_id AND ct.channel_id = c.id AND ct.enabled
             WHERE c.workspace_id = $1 AND c.collected AND public.channel_kind_admitted(c.workspace_id, c.kind)",
        )
        .bind(workspace_id)
        .bind(auth.principal_id)
        .fetch_all(self.pool())
        .await
        .map_err(map_db_error)?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("id").map_err(map_db_error)?,
                    ChannelFacts {
                        name: row.try_get("name").map_err(map_db_error)?,
                        kind: row.try_get("kind").map_err(map_db_error)?,
                        member: row.try_get("member").map_err(map_db_error)?,
                    },
                ))
            })
            .collect()
    }

    async fn mention_candidates(
        &self,
        workspace_id: Uuid,
        channel_ids: &[Uuid],
        from: i64,
        to: i64,
        only: Option<&str>,
    ) -> Result<Vec<Candidate>, ArchiveError> {
        let (first, second) = match only {
            Some(user) => (format!("<@{user}"), format!("<@{user}")),
            None => ("<@".to_owned(), "<!".to_owned()),
        };
        let rows = sqlx::query(
            "SELECT id, channel_id, source_ts_micros, COALESCE(thread_root_ts, source_ts) AS root_ts,
                    author_slack_user_id, subtype, body_text
             FROM messages
             WHERE workspace_id = $1 AND channel_id = ANY($2) AND state = 'visible'
               AND source_ts_micros >= $3 AND source_ts_micros < $4
               AND body_format = 'slack_mrkdwn'
               AND (strpos(body_text, $5) > 0 OR strpos(body_text, $6) > 0)",
        )
        .bind(workspace_id)
        .bind(channel_ids)
        .bind(from)
        .bind(to)
        .bind(first)
        .bind(second)
        .fetch_all(self.pool())
        .await
        .map_err(map_db_error)?;
        rows.iter()
            .map(|row| {
                Ok(Candidate {
                    id: row.try_get("id").map_err(map_db_error)?,
                    channel_id: row.try_get("channel_id").map_err(map_db_error)?,
                    micros: row.try_get("source_ts_micros").map_err(map_db_error)?,
                    root_ts: row.try_get("root_ts").map_err(map_db_error)?,
                    author: row
                        .try_get::<Option<String>, _>("author_slack_user_id")
                        .map_err(map_db_error)?
                        .unwrap_or_default(),
                    subtype: row.try_get("subtype").map_err(map_db_error)?,
                    text: row
                        .try_get::<Option<String>, _>("body_text")
                        .map_err(map_db_error)?
                        .unwrap_or_default(),
                })
            })
            .collect()
    }

    /// When the mentioned people posted in the threads of these messages.  No
    /// text is read.  A reply after the period still counts.
    async fn mention_thread_posts(
        &self,
        workspace_id: Uuid,
        messages: &[Candidate],
        only: Option<&str>,
    ) -> Result<ThreadPosts, ArchiveError> {
        let mut threads = BTreeSet::new();
        let mut targets = BTreeSet::new();
        for message in messages {
            let mentioned = mention_user_ids(&message.text);
            if mentioned.is_empty() {
                continue;
            }
            threads.insert((message.channel_id, message.root_ts.as_str()));
            targets.extend(mentioned);
        }
        if let Some(only) = only {
            targets = BTreeSet::from([only.to_owned()]);
        }
        if threads.is_empty() {
            return Ok(ThreadPosts::new());
        }
        let (channel_ids, roots): (Vec<Uuid>, Vec<&str>) = threads.into_iter().unzip();
        let targets: Vec<String> = targets.into_iter().collect();
        let rows = sqlx::query(
            "SELECT r.channel_id, r.thread_root_ts, r.author_slack_user_id, r.source_ts_micros
             FROM unnest($2::uuid[], $3::text[]) AS t(channel_id, root_ts)
             JOIN messages r ON r.workspace_id = $1 AND r.channel_id = t.channel_id
                            AND r.thread_root_ts = t.root_ts
             WHERE r.state = 'visible' AND r.author_slack_user_id = ANY($4)",
        )
        .bind(workspace_id)
        .bind(&channel_ids)
        .bind(&roots)
        .bind(&targets)
        .fetch_all(self.pool())
        .await
        .map_err(map_db_error)?;
        let mut posts = ThreadPosts::new();
        for row in &rows {
            posts
                .entry((
                    row.try_get("channel_id").map_err(map_db_error)?,
                    row.try_get("thread_root_ts").map_err(map_db_error)?,
                    row.try_get("author_slack_user_id").map_err(map_db_error)?,
                ))
                .or_default()
                .push(row.try_get("source_ts_micros").map_err(map_db_error)?);
        }
        for times in posts.values_mut() {
            times.sort_unstable();
        }
        Ok(posts)
    }

    /// Names, with the priority message rendering uses, and whether each ID is
    /// a bot according to Slack's user list, the directory or the export.
    async fn mention_accounts(
        &self,
        workspace_id: Uuid,
        ids: &BTreeSet<String>,
    ) -> Result<HashMap<String, Account>, ArchiveError> {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let rows = sqlx::query(
            "SELECT ids.slack_user_id,
                    COALESCE(NULLIF(btrim(su.display_name), ''), NULLIF(btrim(lp.display_name), '')) AS name,
                    (su.bot_id IS NOT NULL OR COALESCE(lp.is_bot, false)
                     OR COALESCE(d.account_kind = 'bot', false)) AS bot
             FROM unnest($2::text[]) AS ids(slack_user_id)
             LEFT JOIN slack_users su
               ON su.workspace_id = $1 AND su.slack_user_id = ids.slack_user_id
             LEFT JOIN legacy_user_profiles lp
               ON lp.workspace_id = $1 AND lp.slack_user_id = ids.slack_user_id
             LEFT JOIN workspace_directory_accounts d
               ON d.workspace_id = $1 AND d.slack_user_id = ids.slack_user_id",
        )
        .bind(workspace_id)
        .bind(&ids)
        .fetch_all(self.pool())
        .await
        .map_err(map_db_error)?;
        rows.iter()
            .map(|row| {
                Ok((
                    row.try_get("slack_user_id").map_err(map_db_error)?,
                    Account {
                        name: row.try_get("name").map_err(map_db_error)?,
                        bot: row.try_get("bot").map_err(map_db_error)?,
                    },
                ))
            })
            .collect()
    }

    /// The channels each person is in now.  A person without any stored
    /// membership has no entry.
    async fn mention_memberships(
        &self,
        workspace_id: Uuid,
        ids: &[String],
    ) -> Result<HashMap<String, Vec<Uuid>>, ArchiveError> {
        let rows = sqlx::query(
            "SELECT slack_user_id, channel_id, state = 'active' AS active
             FROM memberships WHERE workspace_id = $1 AND slack_user_id = ANY($2)",
        )
        .bind(workspace_id)
        .bind(ids)
        .fetch_all(self.pool())
        .await
        .map_err(map_db_error)?;
        let mut memberships: HashMap<String, Vec<Uuid>> = HashMap::new();
        for row in &rows {
            let channels = memberships
                .entry(row.try_get("slack_user_id").map_err(map_db_error)?)
                .or_default();
            if row.try_get("active").map_err(map_db_error)? {
                channels.push(row.try_get("channel_id").map_err(map_db_error)?);
            }
        }
        Ok(memberships)
    }

    async fn viewer_slack_user_id(
        &self,
        auth: &AuthContext,
        workspace_id: Uuid,
    ) -> Result<Option<String>, ArchiveError> {
        sqlx::query_scalar(
            "SELECT slack_user_id FROM slack_identity_links
             WHERE principal_id = $1 AND workspace_id = $2 AND verified_at IS NOT NULL
             ORDER BY slack_user_id LIMIT 1",
        )
        .bind(auth.principal_id)
        .bind(workspace_id)
        .fetch_optional(self.pool())
        .await
        .map_err(map_db_error)
    }
}

/// Everyone who sent or is mentioned in these messages.
fn referenced_ids(messages: &[Candidate]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for message in messages {
        ids.insert(message.author.clone());
        ids.extend(mention_user_ids(&message.text));
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: &str = "UALICE00001";
    const BOB: &str = "UBOB0000001";
    const CAROL: &str = "UCAROL00001";
    const BOT: &str = "UBOT0000001";

    fn at(value: &str) -> i64 {
        DateTime::parse_from_rfc3339(value)
            .unwrap()
            .timestamp_micros()
    }

    fn message(micros: i64, author: &str, text: &str) -> Candidate {
        Candidate {
            id: Uuid::from_u128(micros as u128),
            channel_id: Uuid::from_u128(1),
            micros,
            root_ts: "root".to_owned(),
            author: author.to_owned(),
            subtype: None,
            text: text.to_owned(),
        }
    }

    fn bots() -> HashMap<String, Account> {
        HashMap::from([(
            BOT.to_owned(),
            Account {
                name: None,
                bot: true,
            },
        )])
    }

    fn posts(entries: &[(&str, &[i64])]) -> ThreadPosts {
        entries
            .iter()
            .map(|(user, times)| {
                (
                    (Uuid::from_u128(1), "root".to_owned(), (*user).to_owned()),
                    times.to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn counts_people_once_per_message_without_self_bots_or_system_notices() {
        let text = format!("<@{ALICE}> <@{ALICE}|again> <@{BOB}> <@{BOT}> <@USLACKBOT>");
        let mut join = message(3, BOB, &format!("<@{ALICE}> has joined the channel"));
        join.subtype = Some("channel_join".to_owned());
        let mut posted_by_bot = message(4, CAROL, &format!("<@{ALICE}> <!channel>"));
        posted_by_bot.subtype = Some("bot_message".to_owned());
        let messages = [
            // Bob mentions himself: not counted.
            message(1, BOB, &text),
            message(2, BOT, &format!("<@{ALICE}> <!here>")),
            join,
            posted_by_bot,
            message(5, "BWORKFLOW01", &format!("<@{BOB}>")),
            message(6, "USLACKBOT", &format!("<@{BOB}>")),
            message(7, CAROL, "<!channel> <!subteam^S1> <@UALICE00001"),
        ];
        let counted = count(&messages, &bots(), &ThreadPosts::new(), None);
        let targets: Vec<&str> = counted.mentions.iter().map(|m| m.target.as_str()).collect();
        assert_eq!(targets, [ALICE]);
        assert_eq!(counted.from_bots, 4);
        assert_eq!(counted.broadcasts, [(Uuid::from_u128(1), CAROL)]);
        assert_eq!(counted.user_group_messages, 1);
        assert!(
            count(&messages, &bots(), &ThreadPosts::new(), Some(BOB))
                .mentions
                .is_empty()
        );
    }

    #[test]
    fn a_reply_is_the_first_later_post_of_the_person_in_the_same_thread() {
        let mention = format!("<@{ALICE}>");
        let messages = [
            message(100 * SECOND, BOB, &mention),
            message(500 * SECOND, BOB, &mention),
            message(900 * SECOND, BOB, &mention),
        ];
        // The post at the mention's own time and the earlier one do not answer.
        let posts = posts(&[
            (
                ALICE,
                &[50 * SECOND, 100 * SECOND, 160 * SECOND, 800 * SECOND],
            ),
            (CAROL, &[901 * SECOND]),
        ]);
        let counted = count(&messages, &bots(), &posts, None);
        let delays: Vec<Option<i64>> = counted.mentions.iter().map(|m| m.reply_after).collect();
        assert_eq!(delays, [Some(60 * SECOND), Some(300 * SECOND), None]);
        assert_eq!(
            summarize(&counted.mentions),
            MentionCounts {
                received: 3,
                replied: 2,
                unreplied: 1,
                reply_seconds_median: Some(180),
            }
        );
        assert_eq!(
            summarize(counted.mentions.iter().take(1)).reply_seconds_median,
            Some(60)
        );
        assert_eq!(summarize([]), MentionCounts::default());
    }

    #[test]
    fn weeks_start_on_monday_in_japan() {
        // 2026-11-30 is a Monday.
        let monday = at("2026-11-30T00:00:00+09:00");
        assert_eq!(week_start(monday), monday);
        assert_eq!(week_start(monday + WEEK - 1), monday);
        assert_eq!(week_start(monday - 1), monday - WEEK);
        assert_eq!(jst_date(monday), "2026-11-30");
        assert_eq!(jst_date(monday - 1), "2026-11-29");

        let period = |from, to| {
            MentionPeriod::new(
                DateTime::from_timestamp_micros(from).unwrap(),
                DateTime::from_timestamp_micros(to).unwrap(),
            )
        };
        // A short period shows the 12 weeks up to its last week.
        let (first, last) = period(monday, monday + DAY).unwrap().trend_weeks();
        assert_eq!((first, last), (monday - 11 * WEEK, monday));
        // A period that ends exactly on a Monday does not add that week.
        let (_, last) = period(monday - WEEK, monday).unwrap().trend_weeks();
        assert_eq!(last, monday - WEEK);
        let (first, _) = period(monday - 20 * WEEK, monday).unwrap().trend_weeks();
        assert_eq!(first, monday - 20 * WEEK);
        let (first, last) = period(monday - 200 * WEEK, monday).unwrap().trend_weeks();
        assert_eq!((last - first) / WEEK + 1, TREND_MAX_WEEKS);

        assert!(period(monday, monday).is_err());
        assert!(period(monday + 1, monday).is_err());
        assert!(period(-1, monday).is_err());
        assert!(period(monday - (MENTION_MAX_RANGE_DAYS + 1) * DAY, monday).is_err());
    }
}
