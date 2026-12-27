# 0002: Storage, journal redaction, and crash recovery

Status: Accepted

## Context

`halfstep-core` stores conversations, snapshots, journal records, and image blobs in one SQLite database owned by a single blocking Tokio worker. A crash, disk failure, or withdrawal must never lose an acknowledged input, leak withdrawn text into exports, or wedge other conversations.

## Decisions

### SQLite setup, migration, and atomic reads
- **WAL before migration** (`crates/halfstep-core/src/store.rs`): Journal mode cannot change inside a transaction, so WAL configuration runs before schema migration.
- **Locked schema re-read** (`crates/halfstep-core/src/store.rs`): Migration re-reads `user_version` inside the write lock in case another process migrated concurrently.
- **Consistent exports** (`crates/halfstep-core/src/store.rs`): Exporting a conversation reads the snapshot, journal, and image blobs inside a single read transaction.
- **Compact diagnostic offsets** (`crates/halfstep-core/src/failure.rs`): JSON error line and column numbers saturate to `u32` so failure records stay small enough to embed in every saved snapshot.

### Checkpointing, streaming batches, and unsaved state
- **Silent-period checkpoint gating** (`crates/halfstep-core/src/worker.rs`): The stream task tracks whether new text arrived since the last checkpoint (`uncheckpointed`) so silent periods (TTFT, reasoning, web search) do not wake the worker thread every 500 ms. Any non-text update flushes pending batched text first so ordering is preserved. Text arriving after a web step clears the live `web_activity` indicator.
- **Full snapshots absorb deltas** (`crates/halfstep-core/src/worker.rs`): Whenever a full snapshot commits for the active run, `persisted_bytes` advances to the full output length because the snapshot already absorbed every earlier output delta.
- **In-memory recovery on write failures** (`crates/halfstep-core/src/worker.rs`): When a commit fails during a run or start failure, the worker keeps the paused/interrupted snapshot in memory (`unsaved`) and reports the storage error once. The next mutation to that conversation commits the unsaved state first so the journal stays ordered behind the state it builds on.
- **Channel ownership and clean close** (`crates/halfstep-core/src/worker.rs`): `ChatEngine::open_with_config` constructs the handle owning the command sender before awaiting worker startup, so cancelling the open future closes the channel and releases the worker. On shutdown, the worker closes SQLite before sending the reply so a caller exiting immediately afterward cannot race the final WAL checkpoint.

### Recovery and journal privacy
- **Isolation during startup recovery** (`crates/halfstep-core/src/worker.rs`): One unreadable conversation is logged and skipped during recovery so other conversations still open; opening the bad conversation later surfaces the error. Already-paused queues without running attempts or active compaction are not rewritten on launch, avoiding repeated recovery journal rows on every restart.
- **Withdrawn input title hygiene** (`crates/halfstep-core/src/worker.rs`): Dequeue/withdrawal journal events omit the updated title because a replacement title can come from another queued input, and keeping it in the earlier event would leak that text if the other input is also withdrawn later.
- **Replaced pins and titles** (`crates/halfstep-core/src/journal.rs`, `store.rs`): The snapshot transaction blanks earlier pins for the same source and earlier titles when replaced, marking those records `superseded`. Optional titles on input and legacy dequeue records are removed without marking the message superseded. Exports also walk the conversation's journal newest first to redact replacements made by older builds. This avoids an upgrade scan or schema change; untouched legacy rows remain on disk.
- **Race-safe async titles** (`crates/halfstep-core/src/worker.rs`): When an async title request finishes, the worker ignores results if the conversation was deleted, renamed, or superseded by a newer title request.
- **Start failure resilience** (`crates/halfstep-core/src/worker.rs`): `start_failed` ignores missing or unreadable conversations because there is no reachable queue to pause.
