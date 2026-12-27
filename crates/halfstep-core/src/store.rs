use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use rusqlite::types::Type;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};
use serde::Serialize;

use crate::journal::{self, JournalEvent, OutputDelta, Redaction, WITHDRAWN};
use crate::{
    ChatError, ImageAttachment, ImageId, ImageInput, Message, MessageId, Role, RunId, SessionId,
    SessionSnapshot, SessionSummary,
};

/// The schema this build writes. Older versions migrate forward; newer ones are rejected.
pub(crate) const SCHEMA_VERSION: i64 = 9;

/// Version 5 counts each request's history messages instead of listing them and keeps
/// output deltas only until a snapshot absorbs them; version 4 embeds each attachment
/// as base64 with its name and PDF page count; version 3 added explicit encoded images;
/// version 2 added incremental output deltas.
const EXPORT_VERSION: u32 = 5;

/// The original session and journal tables. Never dropped or recreated; version 8
/// moved the snapshot column out of `sessions`.
const SCHEMA_V1: &str = "CREATE TABLE IF NOT EXISTS sessions (
         id TEXT PRIMARY KEY,
         updated_at_ms INTEGER NOT NULL,
         snapshot TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS events (
         sequence INTEGER PRIMARY KEY AUTOINCREMENT,
         session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
         payload TEXT NOT NULL
     );";

/// Picker columns, so listing never reads or decodes transcript snapshots.
const SCHEMA_V2: &str = "ALTER TABLE sessions ADD COLUMN title TEXT NOT NULL DEFAULT '';
     ALTER TABLE sessions ADD COLUMN paused INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE sessions ADD COLUMN pending_count INTEGER NOT NULL DEFAULT 0;
     CREATE INDEX IF NOT EXISTS events_by_session ON events(session_id, sequence);";

/// The last journal sequence already reflected in each snapshot. Later journal rows for
/// that session are output deltas still to be replayed onto it.
const SCHEMA_V3: &str =
    "ALTER TABLE sessions ADD COLUMN projected_sequence INTEGER NOT NULL DEFAULT 0;
     UPDATE sessions SET projected_sequence = COALESCE(
         (SELECT MAX(sequence) FROM events WHERE events.session_id = sessions.id), 0);";

/// Encoded attachments stay out of frequently cloned snapshots and incremental journals.
const SCHEMA_V4: &str = "CREATE TABLE images (
         id TEXT PRIMARY KEY,
         session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
         mime_type TEXT NOT NULL,
         data BLOB NOT NULL
     );
     CREATE INDEX images_by_session ON images(session_id);";

/// How many messages each session holds, so the picker tells an untouched
/// conversation from one renamed to the placeholder title without reading snapshots.
const SCHEMA_V5: &str = "ALTER TABLE sessions ADD COLUMN message_count INTEGER NOT NULL DEFAULT 0;";

/// Whether each session has chat context, so the picker keeps a conversation that has
/// context but no messages. A snapshot holds the field only when it is set, and a quote
/// inside a string value would be escaped, so the text search matches only the field.
const SCHEMA_V6: &str =
    "ALTER TABLE sessions ADD COLUMN has_chat_context INTEGER NOT NULL DEFAULT 0;
     UPDATE sessions SET has_chat_context = 1 WHERE instr(snapshot, '\"chat_context\":') > 0;";

/// Requests count the history messages they sent instead of listing their IDs, which
/// grew every snapshot and run journal record with the square of the conversation's
/// length. Snapshots are rewritten in Rust; see [`count_request_messages`].
const SCHEMA_V7: &str = "UPDATE events SET payload = json_set(
         json_remove(payload, '$.run.context.message_ids'),
         '$.run.context.message_count',
         json_array_length(payload, '$.run.context.message_ids'))
     WHERE json_extract(payload, '$.kind') = 'run_started'
     AND json_type(payload, '$.run.context.message_ids') = 'array';";

/// Snapshots move to their own table, so listing and launch read only the small
/// picker rows instead of walking every transcript's overflow pages, and whether a
/// summary is being written gets a column of its own for recovery.
const SCHEMA_V8: &str = "ALTER TABLE sessions ADD COLUMN compacting INTEGER NOT NULL DEFAULT 0;
     UPDATE sessions SET compacting = 1 WHERE instr(snapshot, '\"compacting\":true') > 0;
     CREATE TABLE snapshots (
         session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
         snapshot TEXT NOT NULL
     );
     INSERT INTO snapshots (session_id, snapshot) SELECT id, snapshot FROM sessions;
     ALTER TABLE sessions DROP COLUMN snapshot;";

/// Output deltas a snapshot already absorbed duplicate the reply that the snapshot and
/// its `run_finished` record hold, so they are deleted; commits now delete them too.
const SCHEMA_V9: &str = "DELETE FROM events WHERE json_extract(payload, '$.kind') = 'output_delta'
     AND sequence <= (SELECT projected_sequence FROM sessions WHERE id = events.session_id);";

/// Snapshots kept decoded after a load or commit, enough for switching between a few
/// conversations without decoding a long transcript on every command.
const CACHED_SESSIONS: usize = 4;

pub(crate) struct Store {
    connection: Connection,
    path: PathBuf,
    /// Recently used snapshots exactly as stored with their output replayed, most
    /// recent last. The worker is the only writer, so every commit refreshes its
    /// entry, and journaling more output or deleting the conversation evicts it.
    cache: RefCell<VecDeque<SessionSnapshot>>,
}

/// Exports one conversation over its own read-only connection, so a large export does
/// not hold up the worker. WAL readers see the last commit before their first read.
pub(crate) struct Exporter {
    path: PathBuf,
}

impl Exporter {
    pub(crate) fn export(self, id: SessionId) -> Result<String, ChatError> {
        let mut connection = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;",
        )?;
        let transaction = connection.transaction()?;

        export(&transaction, id)
    }
}

#[derive(Serialize)]
struct Export {
    schema_version: u32,
    session: SessionSnapshot,
    journal: Vec<serde_json::Value>,
    images: Vec<ExportImage>,
}

#[derive(Serialize)]
struct ExportImage {
    id: ImageId,
    mime_type: String,
    /// The encoded file as standard base64.
    #[serde(serialize_with = "base64_bytes")]
    data: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pages: Option<u32>,
}

impl ExportImage {
    /// The stored bytes carry only their type, so the name and page count come from the
    /// message's descriptor.
    fn new(attachment: &ImageAttachment, image: ImageInput) -> Self {
        Self {
            id: attachment.id,
            mime_type: image.mime_type,
            data: image.data,
            name: attachment.name.clone(),
            pages: attachment.pages,
        }
    }
}

fn base64_bytes<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    use base64::Engine as _;

    serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
}

impl Store {
    pub(crate) fn open(path: &Path) -> Result<Self, ChatError> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }

        let mut connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let schema = schema_version(&connection)?;

        if schema > SCHEMA_VERSION {
            return Err(ChatError::UnsupportedSchema { found: schema });
        }

        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;
             PRAGMA mmap_size = 67108864;",
        )?;

        if schema < SCHEMA_VERSION {
            migrate(&mut connection)?;
        }

        Ok(Self {
            connection,
            path: path.to_owned(),
            cache: RefCell::default(),
        })
    }

    /// Closes the connection and reports a close failure instead of ignoring it on drop.
    ///
    /// Closing the last connection checkpoints the WAL and removes its sidecar files.
    pub(crate) fn close(self) -> Result<(), ChatError> {
        self.connection.close().map_err(|(_, error)| error.into())
    }

    pub(crate) fn load(&self, id: SessionId) -> Result<SessionSnapshot, ChatError> {
        let mut cache = self.cache.borrow_mut();

        if let Some(index) = cache.iter().position(|session| session.id == id) {
            let session = cache.remove(index).expect("the position is in range");
            cache.push_back(session.clone());

            return Ok(session);
        }

        drop(cache);
        let session = load(&self.connection, id)?;
        self.remember(session.clone());

        Ok(session)
    }

    fn remember(&self, session: SessionSnapshot) {
        let mut cache = self.cache.borrow_mut();
        cache.retain(|cached| cached.id != session.id);

        if cache.len() == CACHED_SESSIONS {
            cache.pop_front();
        }

        cache.push_back(session);
    }

    fn forget(&self, id: SessionId) {
        self.cache.borrow_mut().retain(|cached| cached.id != id);
    }

    pub(crate) fn list(&self) -> Result<Vec<SessionSummary>, ChatError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT id, title, updated_at_ms, paused, pending_count, message_count,
             has_chat_context FROM sessions ORDER BY updated_at_ms DESC, id ASC",
        )?;
        let summaries = statement
            .query_map([], summary)?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(summaries)
    }

    /// Sessions that held accepted, unfinished work when the previous process stopped.
    ///
    /// A running attempt always has its input at the head of `pending`: `start` only runs
    /// a nonempty queue, a completed run removes its own input, and steering removes the
    /// head only after stopping the active run. So the pending count,
    /// which every snapshot write refreshes, is a complete filter. Unprojected output is
    /// included as well, so its replay can never be skipped, and so is a summary flag
    /// that earlier builds could leave set after withdrawing its last input.
    pub(crate) fn unfinished(&self) -> Result<Vec<SessionId>, ChatError> {
        let mut statement = self.connection.prepare(
            "SELECT id FROM sessions WHERE pending_count > 0 OR EXISTS (
                 SELECT 1 FROM events WHERE events.session_id = sessions.id
                 AND events.sequence > sessions.projected_sequence)
                 OR compacting = 1
             ORDER BY id ASC",
        )?;
        let ids = statement
            .query_map([], |row| session_id(row, 0))?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ids)
    }

    pub(crate) fn commit(
        &mut self,
        session: &SessionSnapshot,
        event: &JournalEvent,
    ) -> Result<(), ChatError> {
        self.commit_with_images(session, event, &[], &[])
    }

    /// Commits accepted input metadata and its encoded images in the same transaction.
    pub(crate) fn commit_with_images(
        &mut self,
        session: &SessionSnapshot,
        event: &JournalEvent,
        descriptors: &[ImageAttachment],
        images: &[ImageInput],
    ) -> Result<(), ChatError> {
        if descriptors.len() != images.len() {
            return Err(ChatError::Inconsistent(
                "image metadata does not match encoded inputs",
            ));
        }

        let transaction = self.connection.transaction()?;

        if let Some((superseded, message)) = event.supersedes() {
            redact(&transaction, session.id, superseded, message, "superseded")?;
        }

        write_snapshot(&transaction, session, event)?;

        if !descriptors.is_empty() {
            let session_id = session.id.to_string();
            let mut insert_image = transaction.prepare_cached(
                "INSERT INTO images (id, session_id, mime_type, data) VALUES (?1, ?2, ?3, ?4)",
            )?;

            for (descriptor, image) in descriptors.iter().zip(images) {
                insert_image.execute(params![
                    descriptor.id.to_string(),
                    &session_id,
                    image.mime_type,
                    image.data
                ])?;
            }
        }

        transaction.commit()?;
        self.remember(session.clone());

        Ok(())
    }

    /// Commits a snapshot without the withdrawn `message`, deleting its images and
    /// blanking every journal copy of its text and of the first-line title taken from
    /// it, as [`WITHDRAWN`] lists them, so no export can contain it.
    ///
    /// Only output deltas are ever replayed, so the redacted events keep their shape
    /// purely as a record that the input was accepted and withdrawn.
    pub(crate) fn withdraw(
        &mut self,
        session: &SessionSnapshot,
        event: &JournalEvent,
        message: &Message,
    ) -> Result<(), ChatError> {
        let session_id = session.id.to_string();
        let transaction = self.connection.transaction()?;
        redact(
            &transaction,
            session.id,
            WITHDRAWN,
            Some(message.id),
            "withdrawn",
        )?;
        write_snapshot(&transaction, session, event)?;

        for image in &message.images {
            transaction.execute(
                "DELETE FROM images WHERE session_id = ?1 AND id = ?2",
                params![session_id, image.id.to_string()],
            )?;
        }

        transaction.commit()?;
        self.remember(session.clone());

        Ok(())
    }

    pub(crate) fn image(&self, session: SessionId, id: ImageId) -> Result<ImageInput, ChatError> {
        image(&self.connection, session, id)
    }

    /// Journals newly streamed text for a running attempt without rewriting its snapshot.
    pub(crate) fn append_output(
        &mut self,
        session_id: SessionId,
        run_id: RunId,
        text: &str,
    ) -> Result<(), ChatError> {
        let payload = serde_json::to_string(&OutputDelta {
            run_id,
            text: text.into(),
        })?;
        self.forget(session_id);
        self.connection
            .prepare_cached("INSERT INTO events (session_id, payload) VALUES (?1, ?2)")?
            .execute(params![session_id.to_string(), payload])?;

        Ok(())
    }

    pub(crate) fn delete(&mut self, id: SessionId) -> Result<(), ChatError> {
        self.forget(id);
        let removed = self
            .connection
            .prepare_cached("DELETE FROM sessions WHERE id = ?1")?
            .execute([id.to_string()])?;

        if removed == 0 {
            return Err(ChatError::NotFound(id));
        }

        Ok(())
    }

    /// Exports over this connection, for an in-memory store that a second connection
    /// could not open.
    #[cfg(test)]
    pub(crate) fn export(&self, id: SessionId) -> Result<String, ChatError> {
        export(&self.connection, id)
    }

    pub(crate) fn exporter(&self) -> Exporter {
        Exporter {
            path: self.path.clone(),
        }
    }
}

fn load(connection: &Connection, id: SessionId) -> Result<SessionSnapshot, ChatError> {
    let json: Option<String> = connection
        .prepare_cached("SELECT snapshot FROM snapshots WHERE session_id = ?1")?
        .query_row([id.to_string()], |row| row.get(0))
        .optional()?;
    let json = json.ok_or(ChatError::NotFound(id))?;
    let mut session: SessionSnapshot = serde_json::from_str(&json)?;
    replay_output(connection, &mut session)?;

    Ok(session)
}

/// Appends output deltas journaled after the snapshot's watermark, in journal order.
fn replay_output(connection: &Connection, session: &mut SessionSnapshot) -> Result<(), ChatError> {
    let mut statement = connection.prepare_cached(
        "SELECT payload FROM events WHERE session_id = ?1 AND sequence >
         (SELECT projected_sequence FROM sessions WHERE id = ?1) ORDER BY sequence ASC",
    )?;
    let rows = statement.query_map([session.id.to_string()], |row| row.get::<_, String>(0))?;

    for row in rows {
        let payload = row?;
        let delta: OutputDelta<'_> = serde_json::from_str(&payload)?;
        let message = session
            .messages
            .iter_mut()
            .rfind(|message| {
                message.role == Role::Assistant && message.run_id == Some(delta.run_id)
            })
            .ok_or(ChatError::Inconsistent(
                "journaled output has no assistant message",
            ))?;
        message.content.push_str(&delta.text);
    }

    Ok(())
}

fn image(
    connection: &Connection,
    session: SessionId,
    id: ImageId,
) -> Result<ImageInput, ChatError> {
    connection
        .prepare_cached("SELECT mime_type, data FROM images WHERE session_id = ?1 AND id = ?2")?
        .query_row(params![session.to_string(), id.to_string()], |row| {
            Ok(ImageInput {
                mime_type: row.get(0)?,
                data: row.get(1)?,
                name: None,
                pages: None,
            })
        })
        .optional()?
        .ok_or(ChatError::ImageNotFound(id))
}

fn export(connection: &Connection, id: SessionId) -> Result<String, ChatError> {
    let session = load(connection, id)?;
    let mut statement = connection
        .prepare("SELECT payload FROM events WHERE session_id = ?1 ORDER BY sequence ASC")?;
    let rows = statement.query_map([id.to_string()], |row| row.get::<_, String>(0))?;
    let mut journal = Vec::new();

    for row in rows {
        journal.push(serde_json::from_str(&row?)?);
    }

    journal::redact_legacy_history(&mut journal, &session);
    let mut images = Vec::new();

    for message in &session.messages {
        for attachment in &message.images {
            images.push(ExportImage::new(
                attachment,
                image(connection, id, attachment.id)?,
            ));
        }
    }

    Ok(serde_json::to_string_pretty(&Export {
        schema_version: EXPORT_VERSION,
        session,
        journal,
        images,
    })?)
}

/// Upserts the picker columns, journals `event`, moves the watermark past it, since
/// the snapshot already contains every earlier delta, and writes the snapshot once.
///
/// The deltas it absorbs are deleted. Every committed record moves the watermark to
/// itself, so the rows after the old watermark are exactly those deltas.
///
/// When `event` replaces the title, copies in earlier records are cleared first. Callers
/// redact other replaced or withdrawn text in the same transaction.
fn write_snapshot(
    transaction: &Transaction<'_>,
    session: &SessionSnapshot,
    event: &JournalEvent,
) -> Result<(), ChatError> {
    let snapshot = serde_json::to_string(session)?;
    let payload = serde_json::to_string(event)?;
    let id = session.id.to_string();

    if event.replaces_title() {
        transaction.execute(
            "UPDATE events SET payload = CASE json_extract(payload, '$.kind')
                 WHEN 'title_set' THEN json_set(payload, '$.title', '', '$.superseded', json('true'))
                 ELSE json_remove(payload, '$.title') END
             WHERE session_id = ?1 AND json_extract(payload, '$.title') <> ''
             AND json_extract(payload, '$.kind') IN ('title_set', 'accepted', 'edited', 'dequeued')",
            [&id],
        )?;
    }

    transaction
        .prepare_cached(
            "INSERT INTO sessions
             (id, updated_at_ms, title, paused, pending_count, message_count, has_chat_context,
              compacting)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET updated_at_ms = excluded.updated_at_ms,
             title = excluded.title, paused = excluded.paused,
             pending_count = excluded.pending_count, message_count = excluded.message_count,
             has_chat_context = excluded.has_chat_context, compacting = excluded.compacting",
        )?
        .execute(params![
            id,
            i64::try_from(session.updated_at_ms).unwrap_or(i64::MAX),
            session.title,
            session.paused,
            i64::try_from(session.pending.len()).unwrap_or(i64::MAX),
            i64::try_from(session.messages.len()).unwrap_or(i64::MAX),
            session.chat_context.is_some(),
            session.compacting,
        ])?;
    let has_unprojected: bool = transaction
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1 AND sequence >
             (SELECT projected_sequence FROM sessions WHERE id = ?1))",
        )?
        .query_row([&id], |row| row.get(0))?;
    if has_unprojected {
        transaction
            .prepare_cached(
                "DELETE FROM events WHERE session_id = ?1 AND sequence >
                 (SELECT projected_sequence FROM sessions WHERE id = ?1)
                 AND json_extract(payload, '$.kind') = 'output_delta'",
            )?
            .execute([&id])?;
    }
    transaction
        .prepare_cached("INSERT INTO events (session_id, payload) VALUES (?1, ?2)")?
        .execute(params![id, payload])?;
    transaction
        .prepare_cached("UPDATE sessions SET projected_sequence = ?2 WHERE id = ?1")?
        .execute(params![id, transaction.last_insert_rowid()])?;
    transaction
        .prepare_cached(
            "INSERT INTO snapshots (session_id, snapshot) VALUES (?1, ?2)
             ON CONFLICT(session_id) DO UPDATE SET snapshot = excluded.snapshot",
        )?
        .execute(params![id, snapshot])?;

    Ok(())
}

/// Clears the `redactions` fields of this session's journal records, only those about
/// `message` when one is given, and flags each changed record with `marker`.
///
/// Paths and kinds are compile-time constants, never stored or user text.
fn redact(
    transaction: &Transaction<'_>,
    session: SessionId,
    redactions: &[Redaction],
    message: Option<MessageId>,
    marker: &str,
) -> Result<(), ChatError> {
    for redaction in redactions {
        let mut payload = String::from("payload");

        if !redaction.remove.is_empty() {
            let paths = redaction
                .remove
                .iter()
                .map(|path| format!("'{path}'"))
                .collect::<Vec<_>>()
                .join(", ");
            payload = format!("json_remove(payload, {paths})");
        }

        let assignments = redaction
            .blank
            .iter()
            .map(|path| format!("'{path}', ''"))
            .chain(std::iter::once(format!("'$.{marker}', json('true')")))
            .collect::<Vec<_>>()
            .join(", ");
        let mut update = format!(
            "UPDATE events SET payload = json_set({payload}, {assignments})
             WHERE session_id = ?1 AND json_extract(payload, '$.kind') = ?2"
        );

        if redaction.kind == "pinned" && marker == "superseded" {
            update.push_str(
                " AND coalesce(json_extract(payload, '$.record.kind'), 'Pin') = 'Pin'
                  AND json_extract(payload, '$.record.content') <> ''",
            );
        }

        match (redaction.message_id, message) {
            (Some(path), Some(message)) => transaction.execute(
                &format!("{update} AND json_extract(payload, '{path}') = ?3"),
                params![session.to_string(), redaction.kind, message.to_string()],
            )?,
            (None, None) => {
                transaction.execute(&update, params![session.to_string(), redaction.kind])?
            }
            _ => {
                return Err(ChatError::Inconsistent(
                    "a journal redaction does not match its subject",
                ));
            }
        };
    }

    Ok(())
}

fn schema_version(connection: &Connection) -> Result<i64, ChatError> {
    Ok(connection.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

/// Brings any older schema to [`SCHEMA_VERSION`] in one transaction.
///
/// Version 0 also covers a file whose earlier, non-transactional setup created the base
/// tables before recording a version. In the steps that decode snapshots (2 and 5), one
/// that cannot be decoded (or, in step 7, parsed as JSON) aborts the whole migration, leaving the database at its
/// original version rather than hiding a session.
fn migrate(connection: &mut Connection) -> Result<(), ChatError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut version = schema_version(&transaction)?;

    if version > SCHEMA_VERSION {
        return Err(ChatError::UnsupportedSchema { found: version });
    }

    if version == 0 {
        transaction.execute_batch(SCHEMA_V1)?;
        version = 1;
    }

    if version == 1 {
        transaction.execute_batch(SCHEMA_V2)?;
        backfill_summaries(&transaction)?;
        version = 2;
    }

    if version == 2 {
        transaction.execute_batch(SCHEMA_V3)?;
        version = 3;
    }

    if version == 3 {
        transaction.execute_batch(SCHEMA_V4)?;
        version = 4;
    }

    if version == 4 {
        transaction.execute_batch(SCHEMA_V5)?;
        backfill_message_counts(&transaction)?;
        version = 5;
    }

    if version == 5 {
        transaction.execute_batch(SCHEMA_V6)?;
        version = 6;
    }

    if version == 6 {
        transaction.execute_batch(SCHEMA_V7)?;
        count_request_messages(&transaction)?;
        version = 7;
    }

    if version == 7 {
        transaction.execute_batch(SCHEMA_V8)?;
        version = 8;
    }

    if version == 8 {
        transaction.execute_batch(SCHEMA_V9)?;
        version = 9;
    }

    debug_assert_eq!(
        version, SCHEMA_VERSION,
        "every schema version has a migration"
    );
    transaction.pragma_update(None, "user_version", version)?;
    transaction.commit()?;

    Ok(())
}

fn backfill_summaries(transaction: &Transaction<'_>) -> Result<(), ChatError> {
    let mut select = transaction.prepare("SELECT id, snapshot FROM sessions")?;
    let mut update = transaction
        .prepare("UPDATE sessions SET title = ?2, paused = ?3, pending_count = ?4 WHERE id = ?1")?;
    let rows = select.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    for row in rows {
        let (id, snapshot) = row?;
        let session: SessionSnapshot = serde_json::from_str(&snapshot)?;
        update.execute(params![
            id,
            session.title,
            session.paused,
            i64::try_from(session.pending.len()).unwrap_or(i64::MAX),
        ])?;
    }

    Ok(())
}

fn backfill_message_counts(transaction: &Transaction<'_>) -> Result<(), ChatError> {
    let mut select = transaction.prepare("SELECT id, snapshot FROM sessions")?;
    let mut update = transaction.prepare("UPDATE sessions SET message_count = ?2 WHERE id = ?1")?;
    let rows = select.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    for row in rows {
        let (id, snapshot) = row?;
        let session: SessionSnapshot = serde_json::from_str(&snapshot)?;
        update.execute(params![
            id,
            i64::try_from(session.messages.len()).unwrap_or(i64::MAX),
        ])?;
    }

    Ok(())
}

/// Replaces each run's list of request message IDs with their count. The rest of the
/// snapshot is kept as stored, so fields this build does not know survive.
fn count_request_messages(transaction: &Transaction<'_>) -> Result<(), ChatError> {
    let mut select = transaction.prepare(
        "SELECT id, snapshot FROM sessions WHERE instr(snapshot, '\"message_ids\":') > 0",
    )?;
    let mut update = transaction.prepare("UPDATE sessions SET snapshot = ?2 WHERE id = ?1")?;
    let rows = select.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;

    for row in rows {
        let (id, snapshot) = row?;
        let mut session: serde_json::Value = serde_json::from_str(&snapshot)?;
        let runs = session
            .get_mut("runs")
            .and_then(serde_json::Value::as_array_mut);
        let mut changed = false;

        for run in runs.into_iter().flatten() {
            let Some(context) = run
                .get_mut("context")
                .and_then(serde_json::Value::as_object_mut)
            else {
                continue;
            };

            if let Some(serde_json::Value::Array(ids)) = context.remove("message_ids") {
                context.insert("message_count".to_owned(), ids.len().into());
                changed = true;
            }
        }

        if changed {
            update.execute(params![id, session.to_string()])?;
        }
    }

    Ok(())
}

fn summary(row: &Row<'_>) -> rusqlite::Result<SessionSummary> {
    let updated_at_ms: i64 = row.get(2)?;
    let pending_count: i64 = row.get(4)?;
    let message_count: i64 = row.get(5)?;

    Ok(SessionSummary {
        id: session_id(row, 0)?,
        title: row.get(1)?,
        updated_at_ms: u64::try_from(updated_at_ms)
            .map_err(|error| conversion_failure(2, Type::Integer, error))?,
        paused: row.get(3)?,
        pending_count: usize::try_from(pending_count)
            .map_err(|error| conversion_failure(4, Type::Integer, error))?,
        message_count: usize::try_from(message_count)
            .map_err(|error| conversion_failure(5, Type::Integer, error))?,
        has_chat_context: row.get(6)?,
    })
}

fn session_id(row: &Row<'_>, index: usize) -> rusqlite::Result<SessionId> {
    let text: String = row.get(index)?;

    SessionId::parse(&text).map_err(|error| conversion_failure(index, Type::Text, error))
}

fn conversion_failure(
    index: usize,
    kind: Type,
    error: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, kind, Box::new(error))
}
