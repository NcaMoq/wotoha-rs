use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::mpsc,
};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use thiserror::Error;
use tracing::{error, warn};

use crate::{ActiveSnapshot, PlaybackEvent, PlaybackRecord, SCHEMA_VERSION, unix_time_ms};

const LOCAL_MIGRATION: &str = include_str!("../migrations/local/0001_init.sql");
const LOCAL_ARTWORK_MIGRATION: &str = include_str!("../migrations/local/0002_artwork.sql");
const LOCAL_SYNC_MIGRATION: &str = include_str!("../migrations/local/0003_sync_targets.sql");
const LOCAL_PAGE_URL_MIGRATION: &str =
    include_str!("../migrations/local/0004_playback_page_urls.sql");
const LOCAL_PERSONAL_REPLAY_MIGRATION: &str =
    include_str!("../migrations/local/0005_personal_replay.sql");

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("telemetry database I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("telemetry SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("telemetry JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("telemetry worker stopped during startup")]
    WorkerStopped,
    #[error("telemetry worker reported an error: {0}")]
    Worker(String),
    #[error("invalid command-line arguments: {0}")]
    Arguments(String),
}

pub(crate) enum WorkerCommand {
    Checkpoint(Vec<ActiveSnapshot>),
    Finalize(Box<PlaybackEvent>),
    Flush(mpsc::Sender<()>),
}

pub(crate) fn run_worker(
    path: PathBuf,
    receiver: mpsc::Receiver<WorkerCommand>,
    ready: mpsc::Sender<Result<(), StoreError>>,
    overflow: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<WorkerCommand>>>,
) {
    let result = open_database(&path).and_then(|mut connection| {
        recover_interrupted(&mut connection)?;
        let _ = ready.send(Ok(()));
        loop {
            let Ok(command) = receiver.recv() else { break };
            process_command(&mut connection, command);
            while let Ok(command) = receiver.try_recv() {
                process_command(&mut connection, command);
            }
            loop {
                let command = overflow.lock().ok().and_then(|mut queue| queue.pop_front());
                let Some(command) = command else { break };
                process_command(&mut connection, command);
            }
        }
        Ok(())
    });

    if let Err(error) = result {
        let message = error.to_string();
        let _ = ready.send(Err(StoreError::Worker(message.clone())));
        error!(error = message, "telemetry worker stopped");
    }
}

fn process_command(connection: &mut Connection, command: WorkerCommand) {
    match command {
        WorkerCommand::Checkpoint(snapshots) => {
            if let Err(error) = persist_checkpoints(connection, snapshots) {
                error!(error = %error, "failed to checkpoint telemetry state");
            }
        }
        WorkerCommand::Finalize(event) => {
            if let Err(error) = persist_event(connection, &event) {
                error!(error = %error, "failed to persist telemetry event");
            }
        }
        WorkerCommand::Flush(response) => {
            let _ = response.send(());
        }
    }
}

pub(crate) fn open_database(path: &Path) -> Result<Connection, StoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(std::time::Duration::from_secs(3))?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.execute_batch(LOCAL_MIGRATION)?;
    let has_artwork_column = {
        let mut statement = connection.prepare("PRAGMA table_info(playback_history)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        columns
            .filter_map(Result::ok)
            .any(|name| name == "artwork_url")
    };
    if !has_artwork_column {
        connection.execute_batch(LOCAL_ARTWORK_MIGRATION)?;
    }
    let page_url_columns = {
        let mut statement = connection.prepare("PRAGMA table_info(playback_history)")?;
        let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
        columns
            .filter_map(Result::ok)
            .collect::<std::collections::HashSet<_>>()
    };
    if !page_url_columns.contains("request_url") && !page_url_columns.contains("source_url") {
        connection.execute_batch(LOCAL_PAGE_URL_MIGRATION)?;
    } else {
        if !page_url_columns.contains("request_url") {
            connection
                .execute_batch("ALTER TABLE playback_history ADD COLUMN request_url TEXT;")?;
        }
        if !page_url_columns.contains("source_url") {
            connection.execute_batch("ALTER TABLE playback_history ADD COLUMN source_url TEXT;")?;
        }
    }
    connection.execute_batch(LOCAL_SYNC_MIGRATION)?;
    connection.execute_batch(LOCAL_PERSONAL_REPLAY_MIGRATION)?;
    Ok(connection)
}

fn persist_checkpoints(
    connection: &mut Connection,
    snapshots: Vec<ActiveSnapshot>,
) -> Result<(), StoreError> {
    let transaction = connection.transaction()?;
    transaction.execute("DELETE FROM telemetry_active_playbacks", [])?;
    for snapshot in snapshots {
        let payload = serde_json::to_string(&snapshot.playback)?;
        let listeners = serde_json::to_string(&snapshot.listened_nanos)?;
        transaction.execute(
            "INSERT INTO telemetry_active_playbacks \
             (playback_id, guild_id, started_at_ms, checkpoint_at_ms, payload_json, played_nanos, listeners_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                snapshot.playback.playback_id,
                snapshot.playback.guild_id,
                snapshot.playback.started_at_ms,
                snapshot.checkpoint_at_ms,
                payload,
                snapshot.played_nanos.min(i64::MAX as u128) as i64,
                listeners,
            ],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

fn persist_event(connection: &mut Connection, event: &PlaybackEvent) -> Result<(), StoreError> {
    let transaction = connection.transaction()?;
    insert_event(&transaction, event)?;
    transaction.execute(
        "DELETE FROM telemetry_active_playbacks WHERE playback_id = ?1",
        params![event.playback.playback_id],
    )?;
    transaction.commit()?;
    Ok(())
}

pub(crate) fn insert_event(
    transaction: &Transaction<'_>,
    event: &PlaybackEvent,
) -> Result<(), StoreError> {
    let playback = &event.playback;
    transaction.execute(
        "INSERT OR IGNORE INTO playback_history \
         (playback_id, guild_id, source, source_id, request_source, request_source_id, request_url, source_url, title, artist, artwork_url, \
          duration_ms, isrc, requested_by, started_at_ms, ended_at_ms, played_ms, end_reason, enqueue_type, played_ms_quality) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
        params![
            playback.playback_id,
            playback.guild_id,
            playback.source,
            playback.source_id,
            playback.request_source,
            playback.request_source_id,
            playback.request_url,
            playback.source_url,
            playback.title,
            playback.artist,
            playback.artwork_url,
            playback.duration_ms,
            playback.isrc,
            playback.requested_by,
            playback.started_at_ms,
            playback.ended_at_ms,
            playback.played_ms,
            playback.end_reason,
            playback.enqueue_type,
            playback.played_ms_quality,
        ],
    )?;
    let payload = serde_json::to_string(event)?;
    transaction.execute(
        "INSERT OR IGNORE INTO telemetry_outbox \
         (event_id, schema_version, payload_json, created_at_ms) VALUES (?1, ?2, ?3, ?4)",
        params![
            playback.playback_id,
            event.schema_version,
            payload,
            unix_time_ms()
        ],
    )?;
    for listener in &event.listeners {
        transaction.execute(
            "INSERT OR IGNORE INTO listening_history (playback_id, user_id, listened_ms) VALUES (?1, ?2, ?3)",
            params![playback.playback_id, listener.user_id, listener.listened_ms],
        )?;
    }
    Ok(())
}

fn recover_interrupted(connection: &mut Connection) -> Result<(), StoreError> {
    let mut statement = connection.prepare(
        "SELECT payload_json, checkpoint_at_ms, played_nanos, listeners_json \
         FROM telemetry_active_playbacks ORDER BY playback_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut events = Vec::new();
    for row in rows {
        let (payload, checkpoint_at_ms, played_nanos, listeners) = row?;
        let mut playback: PlaybackRecord = serde_json::from_str(&payload)?;
        let listeners: std::collections::BTreeMap<String, u128> = serde_json::from_str(&listeners)?;
        playback.ended_at_ms = checkpoint_at_ms.max(playback.started_at_ms);
        playback.played_ms =
            ((played_nanos.max(0) as u128) / 1_000_000).min(i64::MAX as u128) as i64;
        playback.end_reason = "interrupted".to_owned();
        let listener_rows = listeners
            .into_iter()
            .map(|(user_id, nanos)| crate::ListenerRecord {
                user_id,
                listened_ms: ((nanos / 1_000_000).min(i64::MAX as u128)) as i64,
            })
            .filter(|listener| listener.listened_ms > 0)
            .collect();
        events.push(PlaybackEvent {
            schema_version: SCHEMA_VERSION,
            event_type: "playback.ended".to_owned(),
            playback,
            listeners: listener_rows,
        });
    }
    drop(statement);
    if events.is_empty() {
        return Ok(());
    }
    let transaction = connection.transaction()?;
    for event in &events {
        insert_event(&transaction, event)?;
    }
    transaction.execute("DELETE FROM telemetry_active_playbacks", [])?;
    transaction.commit()?;
    warn!(
        count = events.len(),
        "recovered interrupted telemetry playbacks"
    );
    Ok(())
}

pub fn export_jsonl(
    database_path: impl AsRef<Path>,
    mut writer: impl Write,
) -> Result<usize, StoreError> {
    let connection = open_database(database_path.as_ref())?;
    let mut statement = connection
        .prepare("SELECT payload_json FROM telemetry_outbox ORDER BY created_at_ms, event_id")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut count = 0;
    for row in rows {
        writer.write_all(row?.as_bytes())?;
        writer.write_all(b"\n")?;
        count += 1;
    }
    writer.flush()?;
    Ok(count)
}

pub fn outbox_count(database_path: impl AsRef<Path>) -> Result<u64, StoreError> {
    let connection = open_database(database_path.as_ref())?;
    connection
        .query_row("SELECT COUNT(*) FROM telemetry_outbox", [], |row| {
            read_nonnegative_count(row, 0)
        })
        .map_err(StoreError::from)
}

fn read_nonnegative_count(row: &rusqlite::Row<'_>, column_index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column_index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column_index, value))
}

pub fn outbox_batch(
    database_path: impl AsRef<Path>,
    limit: usize,
    now_ms: i64,
) -> Result<Vec<PlaybackEvent>, StoreError> {
    let connection = open_database(database_path.as_ref())?;
    let mut statement = connection.prepare(
        "SELECT payload_json FROM telemetry_outbox \
         WHERE next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?1 \
         ORDER BY created_at_ms, event_id LIMIT ?2",
    )?;
    let rows = statement.query_map(
        params![now_ms, limit.min(i64::MAX as usize) as i64],
        |row| row.get::<_, String>(0),
    )?;
    rows.map(|row| serde_json::from_str(&row?).map_err(StoreError::from))
        .collect()
}

#[derive(Clone, Debug)]
pub struct PendingSyncEvent {
    pub event: PlaybackEvent,
    pub attempt_count: u32,
}

/// Read a target-specific delivery view without changing or consuming the
/// shared outbox. Each target has its own retry schedule and checkpoint.
pub fn outbox_batch_for_target(
    database_path: impl AsRef<Path>,
    target: &str,
    limit: usize,
    now_ms: i64,
) -> Result<Vec<PendingSyncEvent>, StoreError> {
    let connection = open_database(database_path.as_ref())?;
    let mut statement = connection.prepare(
        "SELECT o.payload_json, COALESCE(s.attempt_count, 0) FROM telemetry_outbox o \
         LEFT JOIN telemetry_sync_status s ON s.target = ?1 AND s.event_id = o.event_id \
         WHERE s.delivery_state IS NULL OR (s.delivery_state = 'pending' AND (s.next_attempt_at_ms IS NULL OR s.next_attempt_at_ms <= ?2)) \
         ORDER BY o.created_at_ms, o.event_id LIMIT ?3",
    )?;
    let rows = statement.query_map(
        params![target, now_ms, limit.min(i64::MAX as usize) as i64],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)),
    )?;
    rows.map(|row| {
        let (payload, attempt_count) = row?;
        Ok(PendingSyncEvent {
            event: serde_json::from_str(&payload)?,
            attempt_count,
        })
    })
    .collect()
}

pub fn mark_target_delivered(
    database_path: impl AsRef<Path>,
    target: &str,
    event_id: &str,
    delivered_at_ms: i64,
) -> Result<(), StoreError> {
    let connection = open_database(database_path.as_ref())?;
    connection.execute(
        "INSERT INTO telemetry_sync_status(target, event_id, delivery_state, attempt_count, delivered_at_ms, next_attempt_at_ms, last_error) \
         VALUES (?1, ?2, 'delivered', 0, ?3, NULL, NULL) \
         ON CONFLICT(target, event_id) DO UPDATE SET delivery_state='delivered', delivered_at_ms=excluded.delivered_at_ms, next_attempt_at_ms=NULL, last_error=NULL",
        params![target, event_id, delivered_at_ms],
    )?;
    Ok(())
}

pub fn defer_target_event(
    database_path: impl AsRef<Path>,
    target: &str,
    event_id: &str,
    error: &str,
    retry_at_ms: i64,
    permanent: bool,
) -> Result<(), StoreError> {
    let connection = open_database(database_path.as_ref())?;
    connection.execute(
        "INSERT INTO telemetry_sync_status(target, event_id, delivery_state, attempt_count, delivered_at_ms, next_attempt_at_ms, last_error) \
         VALUES (?1, ?2, ?3, 1, NULL, ?4, ?5) \
         ON CONFLICT(target, event_id) DO UPDATE SET delivery_state=excluded.delivery_state, attempt_count=telemetry_sync_status.attempt_count+1, delivered_at_ms=NULL, next_attempt_at_ms=excluded.next_attempt_at_ms, last_error=excluded.last_error",
        params![
            target,
            event_id,
            if permanent { "dead_letter" } else { "pending" },
            if permanent { None } else { Some(retry_at_ms) },
            error.chars().take(1000).collect::<String>(),
        ],
    )?;
    Ok(())
}

pub fn target_delivery_counts(
    database_path: impl AsRef<Path>,
    target: &str,
) -> Result<(u64, u64, u64), StoreError> {
    let connection = open_database(database_path.as_ref())?;
    connection.query_row(
        "SELECT \
           (SELECT COUNT(*) FROM telemetry_sync_status WHERE target=?1 AND delivery_state='delivered'), \
           (SELECT COUNT(*) FROM telemetry_outbox o \
              LEFT JOIN telemetry_sync_status s ON s.target=?1 AND s.event_id=o.event_id \
              WHERE s.delivery_state IS NULL OR s.delivery_state='pending'), \
           (SELECT COUNT(*) FROM telemetry_sync_status WHERE target=?1 AND delivery_state='dead_letter')",
        params![target],
        |row| {
            Ok((
                read_nonnegative_count(row, 0)?,
                read_nonnegative_count(row, 1)?,
                read_nonnegative_count(row, 2)?,
            ))
        },
    ).map_err(StoreError::from)
}

/// Mark an event delivered only after the remote transaction has succeeded.
pub fn acknowledge_outbox_event(
    database_path: impl AsRef<Path>,
    event_id: &str,
) -> Result<usize, StoreError> {
    let mut connection = open_database(database_path.as_ref())?;
    let transaction = connection.transaction()?;
    let deleted = transaction.execute(
        "DELETE FROM telemetry_outbox WHERE event_id = ?1",
        params![event_id],
    )?;
    transaction.execute(
        "DELETE FROM telemetry_sync_status WHERE event_id = ?1",
        params![event_id],
    )?;
    transaction.commit()?;
    Ok(deleted)
}

pub fn defer_outbox_event(
    database_path: impl AsRef<Path>,
    event_id: &str,
    error: &str,
    retry_at_ms: i64,
) -> Result<usize, StoreError> {
    let connection = open_database(database_path.as_ref())?;
    connection
        .execute(
            "UPDATE telemetry_outbox SET attempt_count = attempt_count + 1, next_attempt_at_ms = ?2, last_error = ?3 WHERE event_id = ?1",
            params![event_id, retry_at_ms, error.chars().take(1000).collect::<String>()],
        )
        .map_err(StoreError::from)
}

/// Erases both listening rows and request attribution; pending exports are removed too.
pub fn delete_user_data(database_path: impl AsRef<Path>, user_id: &str) -> Result<(), StoreError> {
    let mut connection = open_database(database_path.as_ref())?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM guild_recaps WHERE guild_id IN (SELECT guild_id FROM playback_history WHERE requested_by = ?1 UNION SELECT p.guild_id FROM listening_history l JOIN playback_history p USING (playback_id) WHERE l.user_id = ?1)",
        params![user_id],
    )?;
    transaction.execute(
        "DELETE FROM telemetry_sync_status WHERE event_id IN (SELECT event_id FROM telemetry_outbox \
         WHERE json_extract(payload_json, '$.playback.requested_by') = ?1 \
         OR EXISTS (SELECT 1 FROM json_each(payload_json, '$.listeners') AS listener \
                    WHERE json_extract(listener.value, '$.user_id') = ?1))",
        params![user_id],
    )?;
    transaction.execute(
        "DELETE FROM telemetry_outbox WHERE json_extract(payload_json, '$.playback.requested_by') = ?1 \
         OR EXISTS (SELECT 1 FROM json_each(payload_json, '$.listeners') AS listener \
                    WHERE json_extract(listener.value, '$.user_id') = ?1)",
        params![user_id],
    )?;
    transaction.execute(
        "DELETE FROM listening_history WHERE user_id = ?1",
        params![user_id],
    )?;
    transaction.execute(
        "UPDATE playback_history SET requested_by = NULL WHERE requested_by = ?1",
        params![user_id],
    )?;
    transaction.execute(
        "DELETE FROM user_recaps WHERE user_id = ?1",
        params![user_id],
    )?;
    let mut statement = transaction
        .prepare("SELECT playback_id, listeners_json FROM telemetry_active_playbacks")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut replacements = Vec::new();
    for row in rows {
        let (playback_id, json) = row?;
        let mut listeners: std::collections::BTreeMap<String, u128> = serde_json::from_str(&json)?;
        listeners.remove(user_id);
        replacements.push((playback_id, serde_json::to_string(&listeners)?));
    }
    drop(statement);
    for (playback_id, listeners_json) in replacements {
        transaction.execute(
            "UPDATE telemetry_active_playbacks SET listeners_json = ?2, payload_json = json_set(payload_json, '$.requested_by', NULL) WHERE playback_id = ?1",
            params![playback_id, listeners_json],
        )?;
    }
    transaction.commit()?;
    Ok(())
}

pub fn delete_guild_data(
    database_path: impl AsRef<Path>,
    guild_id: &str,
) -> Result<(), StoreError> {
    let mut connection = open_database(database_path.as_ref())?;
    let transaction = connection.transaction()?;
    transaction.execute(
        "DELETE FROM telemetry_sync_status WHERE event_id IN (SELECT event_id FROM telemetry_outbox WHERE json_extract(payload_json, '$.playback.guild_id') = ?1)",
        params![guild_id],
    )?;
    transaction.execute(
        "DELETE FROM telemetry_outbox WHERE json_extract(payload_json, '$.playback.guild_id') = ?1",
        params![guild_id],
    )?;
    transaction.execute(
        "DELETE FROM telemetry_active_playbacks WHERE guild_id = ?1",
        params![guild_id],
    )?;
    transaction.execute(
        "DELETE FROM playback_history WHERE guild_id = ?1",
        params![guild_id],
    )?;
    transaction.execute(
        "DELETE FROM guild_recaps WHERE guild_id = ?1",
        params![guild_id],
    )?;
    transaction.execute(
        "DELETE FROM user_recaps WHERE guild_id = ?1",
        params![guild_id],
    )?;
    transaction.commit()?;
    Ok(())
}

pub fn import_events(
    database_path: impl AsRef<Path>,
    source_id: &str,
    events: &[PlaybackEvent],
) -> Result<usize, StoreError> {
    let mut connection = open_database(database_path.as_ref())?;
    let transaction = connection.transaction()?;
    let existing: Option<i64> = transaction
        .query_row(
            "SELECT imported_rows FROM telemetry_import_sources WHERE source_id = ?1",
            params![source_id],
            |row| row.get(0),
        )
        .optional()?;
    if existing.is_some() {
        transaction.rollback()?;
        return Ok(0);
    }
    let before: i64 =
        transaction.query_row("SELECT COUNT(*) FROM playback_history", [], |row| {
            row.get(0)
        })?;
    for event in events {
        insert_event(&transaction, event)?;
    }
    let after: i64 = transaction.query_row("SELECT COUNT(*) FROM playback_history", [], |row| {
        row.get(0)
    })?;
    let inserted_rows = after.saturating_sub(before);
    transaction.execute(
        "INSERT INTO telemetry_import_sources (source_id, imported_at_ms, imported_rows) VALUES (?1, ?2, ?3)",
        params![source_id, unix_time_ms(), inserted_rows],
    )?;
    transaction.commit()?;
    Ok(inserted_rows as usize)
}

#[cfg(test)]
mod tests {
    use super::{
        acknowledge_outbox_event, defer_outbox_event, defer_target_event, delete_user_data,
        export_jsonl, import_events, mark_target_delivered, open_database, outbox_batch,
        outbox_batch_for_target, outbox_count, persist_checkpoints, recover_interrupted,
        target_delivery_counts,
    };
    use crate::{ActiveSnapshot, ListenerRecord, PlaybackEvent, PlaybackRecord};
    use rusqlite::Connection;
    use std::collections::BTreeMap;

    fn event(id: &str) -> PlaybackEvent {
        PlaybackEvent::new(
            PlaybackRecord {
                playback_id: id.to_owned(),
                guild_id: "123".to_owned(),
                source: "youtube".to_owned(),
                source_id: None,
                request_source: None,
                request_source_id: None,
                request_url: None,
                source_url: None,
                title: Some("song".to_owned()),
                artist: None,
                artwork_url: None,
                duration_ms: None,
                isrc: None,
                requested_by: Some("456".to_owned()),
                started_at_ms: 10,
                ended_at_ms: 20,
                played_ms: 10,
                end_reason: "completed".to_owned(),
                enqueue_type: "manual".to_owned(),
                played_ms_quality: "legacy_estimate".to_owned(),
            },
            vec![ListenerRecord {
                user_id: "456".to_owned(),
                listened_ms: 5,
            }],
        )
    }

    #[test]
    fn import_is_atomic_idempotent_and_export_keeps_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("telemetry.sqlite3");
        assert_eq!(import_events(&path, "legacy-a", &[event("p1")]).unwrap(), 1);
        assert_eq!(import_events(&path, "legacy-a", &[event("p1")]).unwrap(), 0);
        let connection = Connection::open(&path).unwrap();
        let playback_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM playback_history", [], |row| {
                row.get(0)
            })
            .unwrap();
        let listener_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM listening_history", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!((playback_count, listener_count), (1, 1));
        drop(connection);
        let mut output = Vec::new();
        assert_eq!(export_jsonl(&path, &mut output).unwrap(), 1);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("playback.ended")
        );
        assert_eq!(outbox_count(&path).unwrap(), 1);
    }

    #[test]
    fn schema_query_plan_uses_guild_time_index() {
        let dir = tempfile::tempdir().unwrap();
        let connection = open_database(&dir.path().join("query-plan.sqlite3")).unwrap();
        let mut statement = connection.prepare("EXPLAIN QUERY PLAN SELECT playback_id FROM playback_history WHERE guild_id = ?1 ORDER BY started_at_ms DESC LIMIT 20").unwrap();
        let plans = statement
            .query_map(["1"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plans
                .iter()
                .any(|plan| plan.contains("idx_playback_guild_time")),
            "{plans:?}"
        );
    }

    #[test]
    fn d1_migration_runs_and_uses_expected_query_index() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("../migrations/d1/0001_init.sql"))
            .unwrap();
        let mut statement = connection
            .prepare("EXPLAIN QUERY PLAN SELECT playback_id FROM playback_history WHERE guild_id = ?1 ORDER BY started_at_ms DESC LIMIT 20")
            .unwrap();
        let plans = statement
            .query_map(["1"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plans
                .iter()
                .any(|plan| plan.contains("idx_playback_guild_time")),
            "{plans:?}"
        );
    }

    #[test]
    fn recap_join_query_plans_use_the_guild_and_user_indexes() {
        for migration in [
            include_str!("../migrations/local/0001_init.sql"),
            include_str!("../migrations/d1/0001_init.sql"),
        ] {
            let connection = Connection::open_in_memory().unwrap();
            connection.execute_batch(migration).unwrap();

            let server_plan = connection
                .prepare("EXPLAIN QUERY PLAN SELECT p.playback_id FROM playback_history p LEFT JOIN listening_history l USING (playback_id) WHERE p.guild_id = ?1 AND p.started_at_ms >= ?2 AND p.started_at_ms < ?3 ORDER BY p.started_at_ms DESC")
                .unwrap()
                .query_map(["123", "0", "100"], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                server_plan
                    .iter()
                    .any(|plan| plan.contains("idx_playback_guild_time")),
                "{server_plan:?}"
            );

            let user_plan = connection
                .prepare("EXPLAIN QUERY PLAN SELECT p.playback_id FROM listening_history l INDEXED BY idx_listening_user JOIN playback_history p USING (playback_id) WHERE l.user_id = ?1 AND p.guild_id = ?2 AND p.started_at_ms >= ?3 AND p.started_at_ms < ?4")
                .unwrap()
                .query_map(["456", "123", "0", "100"], |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                user_plan
                    .iter()
                    .any(|plan| plan.contains("idx_listening_user")),
                "{user_plan:?}"
            );
        }
    }

    #[test]
    fn startup_recovers_checkpoint_as_interrupted_without_counting_downtime() {
        let dir = tempfile::tempdir().unwrap();
        let mut connection = open_database(&dir.path().join("recovery.sqlite3")).unwrap();
        let mut playback = event("recovery").playback;
        playback.started_at_ms = 100;
        playback.ended_at_ms = 100;
        persist_checkpoints(
            &mut connection,
            vec![ActiveSnapshot {
                playback,
                checkpoint_at_ms: 200,
                played_nanos: 1_234_000_000,
                listened_nanos: BTreeMap::from([("456".to_owned(), 456_000_000)]),
            }],
        )
        .unwrap();

        recover_interrupted(&mut connection).unwrap();

        let (ended_at_ms, played_ms, reason): (i64, i64, String) = connection
            .query_row(
                "SELECT ended_at_ms, played_ms, end_reason FROM playback_history WHERE playback_id = 'recovery'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let (user_id, listened_ms): (String, i64) = connection
            .query_row(
                "SELECT user_id, listened_ms FROM listening_history WHERE playback_id = 'recovery'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let active_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM telemetry_active_playbacks",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            (ended_at_ms, played_ms, reason.as_str()),
            (200, 1234, "interrupted")
        );
        assert_eq!((user_id.as_str(), listened_ms), ("456", 456));
        assert_eq!(active_count, 0);
        assert_eq!(
            outbox_count(dir.path().join("recovery.sqlite3")).unwrap(),
            1
        );
    }

    #[test]
    fn outbox_retry_ack_and_user_erasure_keep_history_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("outbox.sqlite3");
        import_events(&path, "source-a", &[event("p1")]).unwrap();
        assert_eq!(outbox_batch(&path, 10, 100).unwrap().len(), 1);
        assert_eq!(
            defer_outbox_event(&path, "p1", "temporary", 200).unwrap(),
            1
        );
        assert!(outbox_batch(&path, 10, 199).unwrap().is_empty());
        assert_eq!(outbox_batch(&path, 10, 200).unwrap().len(), 1);
        assert_eq!(acknowledge_outbox_event(&path, "p1").unwrap(), 1);
        assert_eq!(outbox_count(&path).unwrap(), 0);

        import_events(&path, "source-b", &[event("p2")]).unwrap();
        // A user removal also invalidates denormalized server recaps that may
        // contain this member's identity or aggregate contribution.
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "INSERT INTO guild_recaps (guild_id, year, schema_version, generated_at_ms, period_start_ms, period_end_ms, summary_json) VALUES ('123', 2026, 1, 1, 1, 2, '{}')",
                [],
            )
            .unwrap();
        drop(connection);
        delete_user_data(&path, "456").unwrap();
        let connection = Connection::open(&path).unwrap();
        let (playback_count, listener_count, requester, guild_recaps): (
            i64,
            i64,
            Option<String>,
            i64,
        ) = connection
            .query_row(
                "SELECT (SELECT COUNT(*) FROM playback_history), \
                        (SELECT COUNT(*) FROM listening_history), \
                        (SELECT requested_by FROM playback_history WHERE playback_id = 'p2'), \
                        (SELECT COUNT(*) FROM guild_recaps)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (playback_count, listener_count, requester, guild_recaps),
            (2, 0, None, 0)
        );
        assert_eq!(outbox_count(&path).unwrap(), 0);
    }

    #[test]
    fn target_delivery_checkpoint_does_not_consume_the_shared_outbox() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target.sqlite3");
        import_events(&path, "target-source", &[event("p1"), event("p2")]).unwrap();
        assert_eq!(
            target_delivery_counts(&path, "local-dev").unwrap(),
            (0, 2, 0)
        );
        let first = outbox_batch_for_target(&path, "local-dev", 10, 100).unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].attempt_count, 0);

        mark_target_delivered(&path, "local-dev", "p1", 101).unwrap();
        defer_target_event(&path, "local-dev", "p2", "temporary", 1_000, false).unwrap();
        assert_eq!(
            target_delivery_counts(&path, "local-dev").unwrap(),
            (1, 1, 0)
        );
        defer_target_event(&path, "local-dev", "p2", "invalid_event", 0, true).unwrap();
        assert_eq!(
            outbox_batch_for_target(&path, "local-dev", 10, 200)
                .unwrap()
                .len(),
            0
        );
        assert_eq!(outbox_count(&path).unwrap(), 2);
        assert_eq!(
            target_delivery_counts(&path, "local-dev").unwrap(),
            (1, 0, 1)
        );

        // A separate target has independent delivery state and sees both rows.
        assert_eq!(
            outbox_batch_for_target(&path, "production", 10, 200)
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn importing_overlapping_sources_reports_only_new_playbacks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overlap.sqlite3");
        assert_eq!(import_events(&path, "source-a", &[event("p1")]).unwrap(), 1);
        assert_eq!(import_events(&path, "source-b", &[event("p1")]).unwrap(), 0);
        let connection = Connection::open(path).unwrap();
        let imported_rows: i64 = connection
            .query_row(
                "SELECT imported_rows FROM telemetry_import_sources WHERE source_id = 'source-b'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(imported_rows, 0);
    }
}
