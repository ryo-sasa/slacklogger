# Initial implementation agreement

> **状態（2026-11-08）**：開発初期（D0）の分担と API の約束。分担の記述は当時のもので、型と API の約束は現在のコードでも有効なものが多い。現行の構成は [構成と現行仕様](architecture.md)、開発手順は [開発と試験](development.md)。

This is an implementation contract for parallel work, subordinate to design v1.1. Root owns workspace Cargo.toml, CLI, deployment, and integration. Use Rust 2024, Tokio, axum 0.8, SQLx 0.8, PostgreSQL 16, pgvector 0.8.x (versions verified during bootstrap). D0 only. Native Linux packages; no Docker prerequisite. API loopback 127.0.0.1:8080, development PostgreSQL 127.0.0.1:55432.

## Ownership

- Core agent: crates/archive-core/** and tests/fixtures/slack/**.
- Store agent: crates/archive-adapters/** and migrations/**. Store tests may live under that crate.
- API agent: apps/slacklogger/src/api.rs, apps/slacklogger/src/lib.rs, apps/slacklogger/Cargo.toml, contracts/**, apps/slacklogger/tests/**. Root owns main.rs.
- Ask root before cross-boundary changes. Add dependencies to your crate using workspace = true when available; tell root about new shared dependencies.

## Core public API (re-export from archive_core)

Use serde Serialize/Deserialize on data objects and Clone/Debug where sensible. Never Debug-print tokens/raw bodies in application logs.

- `SlackTs`: validated original timestamp string, `parse(&str) -> Result<Self, ArchiveError>`, `as_str() -> &str`, `micros() -> i64`; strict decimal seconds + exactly six fractional digits, no floats, checked arithmetic; serde string. Reject aliases such as leading zeros except zero itself. Implement equality/order consistently by numeric value.
- `ArchiveError`: `InvalidInput(&'static str)`, `Unauthenticated`, `NotFound`, `Forbidden`, `CursorStale`, `Unavailable`, `SemanticUnavailable`, `Conflict`, `Internal`. Implement Display via static/redacted messages and `code() -> &'static str`.
- `AuthContext { principal_id: Uuid }`; only server constructs from validated opaque bearer sessions, not user headers.
- `SourceKind`: Event/History/Import (serde snake_case).
- `SourceKey { team_id: String, channel_id: String, ts: SlackTs }`.
- `FileInput { slack_file_id: String, name: String, mime_type: Option<String>, size: Option<i64> }` (metadata only; remote URLs are not fetched).
- `Change` serde internally tagged `kind`, snake_case variants `Upsert { text: String, author_id: String, thread_ts: Option<SlackTs>, subtype: Option<String>, files: Vec<FileInput> }`, `Delete`.
- `IngestEvent { workspace_id: Uuid, event_id: String, source: SourceKey, source_kind: SourceKind, source_version: SlackTs, change: Change }`. Add `validate()` for bounds and source/thread identities. Payload uses nested `change`, not flattened. Stable hash may be a helper.
- `IngestPage { workspace_id: Uuid, channel_id: Uuid, checkpoint_key: String, next_cursor: Option<String>, events: Vec<IngestEvent> }`; page commit + checkpoint atomic. Maximum page 1000 events.
- `ApplyOutcome` enum Applied/Duplicate/Stale/Tombstoned/Uncertain; `IngestReport { applied: u64, duplicate: u64, stale: u64, tombstoned: u64, uncertain: u64 }` with default.
- `Principal { id: Uuid, display_name: String }`.
- `Channel { id: Uuid, workspace_id: Uuid, slack_channel_id: String, name: String, kind: String }`.
- `MessageSource { team_id: String, channel_id: String, ts: String, thread_ts: Option<String> }`.
- `MessageBody { text: String, format: String }`; `Author { slack_user_id: String, display_name: Option<String> }`; `ThreadInfo { parent_missing: bool, stored_reply_count: i64 }`.
- `FileMetadata { id: Uuid, name: String, mime_type: Option<String>, size: Option<i64>, state: String }`.
- `Message { id: Uuid, workspace_id: Uuid, channel_id: Uuid, source: MessageSource, author: Author, body: MessageBody, thread: ThreadInfo, files: Vec<FileMetadata>, state: String, content_version: String }`.
- `PageRequest { limit: u32, cursor: Option<String> }`; `Page<T> { items: Vec<T>, next_cursor: Option<String> }`.
- `ThreadResponse { parent: Option<Message>, parent_missing: bool, replies: Page<Message> }`.
- `SearchMode`: Literal/Semantic/Hybrid serde snake_case.
- `SearchRequest { query: String, mode: SearchMode, channel_ids: Vec<Uuid>, sender_ids: Vec<String>, from: Option<DateTime<Utc>>, to: Option<DateTime<Utc>>, limit: u32, cursor: Option<String> }`. Serde defaults: literal, empty filters, limit 20. Limits query 2000 Unicode chars, limit 1..100. Hybrid initially explicit UnsupportedMode via InvalidInput("unsupported_mode").
- `SearchHit { message: Message, score: Option<f64> }`; `SearchResponse { items: Vec<SearchHit>, next_cursor: Option<String>, executed_modes: Vec<SearchMode>, partial: bool }`.
- `ArchiveStatus { channel_count: i64, message_count: i64, pending_jobs: i64, semantic_ready: bool, mode: String }`. Counts must include only authorized channels.
- `ModelSpec { name: String, revision: String, dimensions: usize, is_fake: bool }`; async `EmbeddingProvider` trait: `fn spec(&self) -> ModelSpec`, `async fn embed(&self, text: &str) -> Result<Vec<f32>, ArchiveError>`. `FakeEmbeddingProvider` deterministic finite unit vectors, explicitly fake; helper `validate_embedding`.
- Core owns synthetic fixture source/parsing helpers. Fixtures include two workspaces/two disjoint principals/channels, bot, child before parent, edit before stale snapshot, tombstone before import, duplicate IDs, files metadata. No real logs.

## PgStore API (re-export from archive_adapters)

`PgStore` Clone with `new(pool: PgPool, cursor_key: Vec<u8>) -> Result<Self, ArchiveError>`; requires >=32 byte cursor key. `pool(&self) -> &PgPool` for CLI/testing. `migrate(pool: &PgPool) -> Result<(), ArchiveError>` standalone owner-only method. SQLx dynamic queries (no compile-time DB connection).

Methods async, `Result<T, ArchiveError>`:
- `authenticate(&self, bearer: &str) -> AuthContext` (SHA-256 token digest; expiry/disabled principal checked per request).
- `me(&self, auth: &AuthContext) -> Principal`.
- `channels(&self, auth, workspace_id: Uuid, page: PageRequest) -> Page<Channel>`.
- `messages(&self, auth, workspace_id, channel_id, page: PageRequest) -> Page<Message>` (top-level only).
- `message(&self, auth, workspace_id, message_id) -> Message`.
- `thread(&self, auth, workspace_id, message_id, page: PageRequest) -> ThreadResponse` (can start from a reply when parent missing).
- `search(&self, auth, workspace_id, request: SearchRequest) -> SearchResponse` (literal escape %, _, backslash; semantic 503 until a real provider is connected; do not mark fake ready).
- `status(&self, auth, workspace_id) -> ArchiveStatus`.
- `file_metadata(&self, auth, workspace_id, file_id) -> FileMetadata` (at least one visible authorized message reference, else NotFound; content delivery pending -> 503).
- `ingest_page(&self, page: IngestPage) -> IngestReport` (atomic, allowlist validated before raw persistence, serialize same natural key, sticky tombstones, same-version conflict uncertain, no data resurrection).
- `apply_event(&self, event: IngestEvent) -> ApplyOutcome` (transaction; share implementation with ingest_page).
- `health(&self) -> bool` DB schema and SELECT check; no secrets/details.

Use explicit server-side relational authz joins for current memberships, verified identity links, enabled accounts/workspace/collection targets, non-unknown channel, and fresh membership timestamps. All endpoints must recheck; inaccessible resources indistinguishable from nonexistent. Restrict counts too. Cursor HMAC SHA256: principal, resource IDs, policy/authz epoch, filter/sort hash, expiry. Root secrets stored outside repo. A new membership policy generation invalidates existing cursors.

Schema supports principals, sessions, workspaces, identity links, channels, memberships, collection targets, messages, tombstones, inbox, checkpoints, files/message_files, jobs, model registry and embeddings. Give root precise table/seed expectations once drafted. Migrations run as owner; application tests must use nonowner reader/writer role. Force RLS is not claimed until separately proved. Defense-in-depth application authorization is mandatory now.

Jobs: provide documented public claim/complete/retry methods. Lease tokens and expiry prevent stale worker commits; source version/deletion checked at result commit; atomic upsert embeddings. Store agent may design these signatures, notify root promptly. Vector column may have unspecified dimensions with explicit model dimension validation; no forced fake dimensions for future models. Keep extension schema public, app tables schema public on dedicated disposable development databases. No other databases touched.

## HTTP API

`archive app library` exposes `pub mod api`; `api::router(store: PgStore) -> axum::Router`. All /api/v1 endpoints require opaque Bearer token via store.authenticate; never x-user-id bypass. Health endpoints management-only loopback (server CLI binds loopback only). Match API_Data_Model v1.1 paths. Axum 0.8 route captures use `{workspace_id}`. Page query default 50/max200. JSON errors `{error:{code,message,request_id}}` with safe static messages and correlation IDs. Errors must not include tokens/body/SQL. Body/timeout/concurrency limits. No browser UI, no public bind option in D0. CORS is not authorization.

## Runtime and milestones

All original source files and company exports remain unchanged. This checkout is new. Root syncs only this repository to WSL, excluding target/.git/runtime/secrets. Runtime data: `/srv/slacklogger/dev/pgdata`, source separate. Root will seed isolated DB test identities and random opaque session secrets, provide CLI serve/migrate/ingest/status/worker commands, and test with real PostgreSQL. No external cloud credentials needed. Fake semantic pipeline is labeled D0; real-model Japanese search quality is a separate gate. Reach working P1 before expanding.
