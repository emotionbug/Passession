use super::{RESIDENT_BYTES, RESIDENT_ROWS, Timeline};
use crate::providers::pi_omp::{ToolJournal, ToolRecord};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

#[path = "timeline_storage/text_tail.rs"]
mod text_tail;
use text_tail::TextTail;

const UPSERT_ROW: &str = "INSERT INTO timeline_rows(position, row_json) VALUES (?1, ?2) \
    ON CONFLICT(position) DO UPDATE SET row_json = excluded.row_json";
const UPDATE_METADATA: &str =
    "UPDATE timeline_metadata SET epoch = ?1, next_seq = ?2, min_seq = ?3,
    version = ?4 + 2 * EXISTS(SELECT 1 FROM timeline_omp_tools) WHERE id = 1";
// Keep file authority out of row_json. Replacement and individual lifecycle
// updates retire their old reference in the same transaction as the row.
const TOOL_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS timeline_omp_tools (
    seq INTEGER NOT NULL, call_id TEXT NOT NULL, agent_id TEXT NOT NULL, epoch TEXT NOT NULL,
    record TEXT NOT NULL, PRIMARY KEY(seq, call_id)
);
CREATE TRIGGER IF NOT EXISTS timeline_omp_update AFTER UPDATE ON timeline_rows
WHEN json_extract(old.row_json,'$.item.metadata.toolDetailDeferred') = 1
BEGIN DELETE FROM timeline_omp_tools WHERE seq = json_extract(old.row_json,'$.seqEnd')
    AND call_id = json_extract(old.row_json,'$.item.callId'); END;
CREATE TRIGGER IF NOT EXISTS timeline_omp_delete AFTER DELETE ON timeline_rows
WHEN json_extract(old.row_json,'$.item.metadata.toolDetailDeferred') = 1
BEGIN DELETE FROM timeline_omp_tools WHERE seq = json_extract(old.row_json,'$.seqEnd')
    AND call_id = json_extract(old.row_json,'$.item.callId'); END;";
const READ_METADATA: &str =
    "SELECT version, agent_id, epoch, next_seq, min_seq FROM timeline_metadata WHERE id = 1";
// Row mutations invalidate native revision certificates in the same transaction.
const REVISION_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS timeline_native_revision (
    id INTEGER PRIMARY KEY CHECK(id = 1), revision_json TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS timeline_revision_insert AFTER INSERT ON timeline_rows
BEGIN DELETE FROM timeline_native_revision; END;
CREATE TRIGGER IF NOT EXISTS timeline_revision_update AFTER UPDATE ON timeline_rows
BEGIN DELETE FROM timeline_native_revision; END;
CREATE TRIGGER IF NOT EXISTS timeline_revision_delete AFTER DELETE ON timeline_rows
BEGIN DELETE FROM timeline_native_revision; END;";
const CREATE_PAGE_INDEX: &str = "CREATE INDEX timeline_rows_page ON timeline_rows(\
    position, json_extract(row_json, '$.seqStart'), \
    json_extract(row_json, '$.seqEnd'), json_extract(row_json, '$.sourceSeqRanges'))";
const STORED_PAGE_START: &str = "SELECT json_extract(row_json, '$.seqStart') \
    FROM timeline_rows INDEXED BY timeline_rows_page WHERE position = ?1";
const STORED_TAIL_ROWS: &str = "SELECT p.position, json_extract(p.row_json, '$.seqStart'), \
    json_extract(p.row_json, '$.seqEnd'), json_extract(p.row_json, '$.sourceSeqRanges'), r.row_json \
    FROM timeline_rows AS p INDEXED BY timeline_rows_page \
    CROSS JOIN timeline_rows AS r ON r.position = p.position \
    WHERE p.position >= ?1 AND p.position < ?2 ORDER BY p.position DESC";
// Select by display position, even when sequence starts are out of order.
// Keep the existence probe separate so the lookahead never reads a body.
const STORED_BEFORE_ROWS: &str = "SELECT p.position, json_extract(p.row_json, '$.seqStart'), \
    json_extract(p.row_json, '$.seqEnd'), json_extract(p.row_json, '$.sourceSeqRanges'), r.row_json \
    FROM timeline_rows AS p INDEXED BY timeline_rows_page \
    CROSS JOIN timeline_rows AS r ON r.position = p.position \
    WHERE p.position < ?1 AND json_extract(p.row_json, '$.seqStart') <= ?2 \
    ORDER BY p.position DESC LIMIT ?3";
const STORED_BEFORE_OLDER: &str = "SELECT EXISTS(SELECT 1 \
    FROM timeline_rows INDEXED BY timeline_rows_page \
    WHERE position < ?1 AND json_extract(row_json, '$.seqStart') <= ?2)";
// Seek by the sequence envelope, not display position. It is only a coarse
// filter: a row can have gaps, overlapping ranges or a nonmonotonic range list.
const STORED_AFTER_CANDIDATES: &str = "SELECT p.position, json_extract(p.row_json, '$.seqStart'), \
    json_extract(p.row_json, '$.seqEnd'), json_extract(p.row_json, '$.sourceSeqRanges') \
    FROM timeline_rows AS e INDEXED BY timeline_rows_end \
    CROSS JOIN timeline_rows AS p INDEXED BY timeline_rows_page ON p.position = e.position \
    WHERE json_extract(e.row_json, '$.seqEnd') >= ?1 AND e.position < ?2 \
    AND json_extract(p.row_json, '$.seqStart') <= ?3 \
    ORDER BY json_extract(e.row_json, '$.seqEnd'), e.position";
// Do not stop on an adjacent non-overlap: an old tool can complete inside
// the current window even when intervening rows ended before the window.
const STORED_PREVIOUS_OVERLAP: &str = "SELECT MAX(position) \
    FROM timeline_rows INDEXED BY timeline_rows_end \
    WHERE json_extract(row_json, '$.seqEnd') >= ?1 AND position < ?2";
/// Each overlap probe visits every row ending inside the window, which grows
/// as the window does. A longer chain of overlapping lifecycles takes one
/// reverse pass over the earlier rows' sequence bounds instead.
const OVERLAP_PROBES: usize = 8;
const STORED_BOUNDS_BEFORE: &str = "SELECT position, json_extract(row_json, '$.seqStart'), \
    json_extract(row_json, '$.seqEnd') \
    FROM timeline_rows INDEXED BY timeline_rows_page WHERE position < ?1 ORDER BY position DESC";
const MESSAGE_KINDS: &str =
    "json_extract(row_json, '$.item.type') IN ('user_message', 'assistant_message')";
static SEARCH_ROWS_ORDERED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT row_json FROM timeline_rows INDEXED BY timeline_rows_search
         WHERE {MESSAGE_KINDS} AND json_extract(row_json, '$.seqEnd') > ?2 AND position < ?1
         ORDER BY json_extract(row_json, '$.seqEnd'), position"
    )
});
static SEARCH_ROWS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT r.row_json FROM (
            SELECT position FROM timeline_rows INDEXED BY timeline_rows_search
            WHERE {MESSAGE_KINDS} AND json_extract(row_json, '$.seqEnd') > ?2 AND position < ?1
            ORDER BY position LIMIT -1
        ) AS candidates CROSS JOIN timeline_rows AS r ON r.position = candidates.position"
    )
});
const SEARCH_ROWS_LEGACY: &str = "SELECT row_json FROM timeline_rows WHERE position < ?1 \
    AND json_extract(row_json, '$.seqEnd') > ?2 \
    AND json_extract(row_json, '$.item.type') IN ('user_message', 'assistant_message') \
    ORDER BY position";
/// Page metadata of the stored rows before a resident tail.
const STORED_PAGE_METADATA: &str = "SELECT position, json_extract(row_json, '$.seqStart'), \
    json_extract(row_json, '$.seqEnd'), json_extract(row_json, '$.sourceSeqRanges') \
    FROM timeline_rows INDEXED BY timeline_rows_page WHERE position < ?1 ORDER BY position";
// Walk back at most the resident tail, even if a very early tool finished last.
const STORED_SEQ_END: &str = "SELECT json_extract(row_json, '$.seqEnd') \
    FROM timeline_rows INDEXED BY timeline_rows_end WHERE position < ?1 \
    ORDER BY json_extract(row_json, '$.seqEnd') DESC LIMIT 1";
const ROW_AT: &str = "SELECT position, row_json FROM timeline_rows WHERE position = ?1";
const SCAN_ROWS: &str =
    "SELECT position, row_json FROM timeline_rows WHERE position < ?1 ORDER BY position";
const FORK_ROWS: &str =
    "SELECT row_json FROM timeline_rows WHERE position < ?1 ORDER BY position DESC";
const FORK_BEFORE: &str = "SELECT r.row_json FROM timeline_rows AS p INDEXED BY timeline_rows_page
    CROSS JOIN timeline_rows AS r ON r.position = p.position
    WHERE p.position < ?1 AND json_extract(p.row_json, '$.seqEnd') <= ?2 ORDER BY p.position DESC";
// Read bounds from the covering page index. A tool near the start of a
// checkpoint can complete after the selected response, outside the visible tail.
const FORK_BOUNDS: &str = "SELECT
    COUNT(*) FILTER (WHERE json_extract(row_json, '$.seqEnd') <= ?2),
    COUNT(*) FILTER (WHERE json_extract(row_json, '$.seqEnd') = ?2) > 0,
    COUNT(*) FILTER (WHERE json_extract(row_json, '$.seqStart') <= ?2
                        AND json_extract(row_json, '$.seqEnd') > ?2) > 0
    FROM timeline_rows INDEXED BY timeline_rows_page WHERE position < ?1";
const SCAN_KINDS: &str = "SELECT position, row_json FROM timeline_rows WHERE position < ?1 \
    AND json_extract(row_json, '$.item.type') IN (?2, ?3) ORDER BY position";
const LAST_OF_KIND: &str = "SELECT position, row_json FROM timeline_rows WHERE position < ?1 \
    AND position >= ?3 AND json_extract(row_json, '$.item.type') = ?2 ORDER BY position DESC LIMIT 1";
const ENDING_AT: &str = "SELECT position, row_json FROM timeline_rows WHERE position < ?1 \
    AND json_extract(row_json, '$.seqEnd') = ?2 ORDER BY position LIMIT 1";
/// The on-disk index stores a bare `callId` or `pluginId/id`. Resolve the
/// scope in the lookup so existing checkpoints need no index rebuild.
const IDENTITY_KEY: &str = "CASE json_extract(row_json, '$.item.type') \
    WHEN 'tool_call' THEN CASE json_type(row_json, '$.item.callId') \
    WHEN 'text' THEN json_extract(row_json, '$.item.callId') END \
    WHEN 'plugin' THEN CASE WHEN json_type(row_json, '$.item.pluginId') = 'text' \
    AND json_type(row_json, '$.item.id') = 'text' \
    THEN json_extract(row_json, '$.item.pluginId') || '/' || json_extract(row_json, '$.item.id') \
    END END";
/// A submitted user message's string `clientMessageId`.
const SUBMITTED_KEY: &str = "CASE WHEN json_extract(row_json, '$.item.type') = 'user_message' \
    AND json_type(row_json, '$.item.clientMessageId') = 'text' \
    THEN json_extract(row_json, '$.item.clientMessageId') END";
/// Identity lookups for rows outside the resident tail, maintained by SQLite.
static LOOKUP_INDEXES: LazyLock<[(&str, String); 2]> = LazyLock::new(|| {
    [
        (
            "timeline_rows_identity",
            format!(
                "CREATE INDEX timeline_rows_identity ON timeline_rows({IDENTITY_KEY}, position)"
            ),
        ),
        (
            "timeline_rows_submitted",
            format!(
                "CREATE INDEX timeline_rows_submitted ON timeline_rows({SUBMITTED_KEY}, position)"
            ),
        ),
    ]
});
/// Use the call index before inspecting ranges. Calls can share an ID across
/// turns and can skip source sequences when other messages arrive in between.
static FIND_TOOL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT position, row_json FROM timeline_rows WHERE {IDENTITY_KEY} = ?1
         AND position < ?2 AND json_extract(row_json, '$.item.type') = 'tool_call'
         AND EXISTS (SELECT 1 FROM json_each(row_json, '$.sourceSeqRanges') AS r
                     WHERE ?3 BETWEEN json_extract(r.value, '$.startSeq')
                                  AND json_extract(r.value, '$.endSeq'))
         LIMIT 1"
    )
});
/// The latest stored row with an identity: `identities` keeps the latest.
static FIND_IDENTITY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT position, row_json FROM timeline_rows WHERE {IDENTITY_KEY} = ?1 \
        AND position < ?2 AND json_extract(row_json, '$.item.type') = ?3 \
        AND CASE ?3 WHEN 'tool_call' THEN json_extract(row_json, '$.turnId') \
        ELSE json_extract(row_json, '$.item.pluginId') END IS ?4 ORDER BY position DESC LIMIT 1"
    )
});
/// The first stored submission of a client message: `submitted` keeps the first.
static FIND_SUBMITTED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT position, row_json FROM timeline_rows WHERE {SUBMITTED_KEY} = ?1 \
        AND position < ?2 ORDER BY position LIMIT 1"
    )
});

/// The tail need not validate all stored rows on every read. SQLite maintains
/// the count and the sparse set of invalid metadata positions with each write.
/// Keep this predicate equivalent to `valid_page_metadata`.
fn invalid_page_metadata_sql(row_json: &str) -> String {
    let start = format!("json_extract({row_json}, '$.seqStart')");
    let end = format!("json_extract({row_json}, '$.seqEnd')");
    let ranges = format!("json_extract({row_json}, '$.sourceSeqRanges')");
    let a = "json_extract(r.value, '$.startSeq')";
    let b = "json_extract(r.value, '$.endSeq')";
    format!(
        "CASE
            WHEN typeof({start}) != 'integer' OR typeof({end}) != 'integer'
                OR {start} <= 0 OR {end} < {start} THEN 1
            WHEN json_type({row_json}, '$.sourceSeqRanges') IS NOT 'array'
                OR json_array_length({ranges}) = 0 THEN 1
            ELSE EXISTS (
                SELECT 1 FROM json_each({ranges}) AS r WHERE CASE
                    WHEN r.type != 'object' THEN 1
                    WHEN json_type(r.value, '$.startSeq') IS NOT 'integer'
                        OR json_type(r.value, '$.endSeq') IS NOT 'integer'
                        OR typeof({a}) != 'integer' OR typeof({b}) != 'integer' THEN 1
                    ELSE {a} < {start} OR {b} < {a} OR {b} > {end}
                END
            )
        END"
    )
}

static PAGE_SCHEMA: LazyLock<String> = LazyLock::new(|| {
    let existing_invalid = invalid_page_metadata_sql("row_json");
    let inserted_invalid = invalid_page_metadata_sql("new.row_json");
    // In ordinary histories message ends increase in display order. In that
    // case the sequence range streams immediately without sorting even keys.
    // Seeded/repaired histories can break that ordering. Conservatively latch
    // the fallback until the projection is replaced; edits that remove an
    // inversion need not rescan the history just to remove the latch.
    let check_message_order = format!(
        "UPDATE timeline_page_state SET search_ordered = 0
         WHERE id = 1 AND search_ordered = 1
         AND json_extract(new.row_json, '$.item.type') IN ('user_message', 'assistant_message')
         AND (
            EXISTS (SELECT 1 FROM timeline_rows INDEXED BY timeline_rows_search
                WHERE {MESSAGE_KINDS} AND position < new.position
                AND json_extract(row_json, '$.seqEnd') > json_extract(new.row_json, '$.seqEnd'))
            OR EXISTS (SELECT 1 FROM timeline_rows NOT INDEXED
                WHERE position > new.position AND {MESSAGE_KINDS}
                AND json_extract(row_json, '$.seqEnd') < json_extract(new.row_json, '$.seqEnd'))
         );"
    );
    format!(
        "CREATE INDEX IF NOT EXISTS timeline_rows_end ON timeline_rows(
            json_extract(row_json, '$.seqEnd'), position
        );
        CREATE INDEX IF NOT EXISTS timeline_rows_search ON timeline_rows(
            json_extract(row_json, '$.seqEnd'), position
        ) WHERE {MESSAGE_KINDS};
        CREATE TABLE IF NOT EXISTS timeline_page_state (
            id INTEGER PRIMARY KEY CHECK(id = 1), row_count INTEGER NOT NULL,
            search_ordered INTEGER NOT NULL
        );
        INSERT INTO timeline_page_state
            SELECT 1, (SELECT count(*) FROM timeline_rows), NOT EXISTS (
                SELECT 1 FROM (
                    SELECT json_extract(row_json, '$.seqEnd') AS last_seq,
                        lag(json_extract(row_json, '$.seqEnd')) OVER (ORDER BY position) AS previous_seq
                    FROM timeline_rows WHERE {MESSAGE_KINDS}
                ) WHERE last_seq < previous_seq
            );
        CREATE TABLE IF NOT EXISTS timeline_invalid_page_rows (position INTEGER PRIMARY KEY);
        INSERT INTO timeline_invalid_page_rows
            SELECT position FROM timeline_rows WHERE {existing_invalid};
        CREATE TRIGGER IF NOT EXISTS timeline_page_insert AFTER INSERT ON timeline_rows BEGIN
            UPDATE timeline_page_state SET row_count = row_count + 1 WHERE id = 1;
            INSERT INTO timeline_invalid_page_rows SELECT new.position WHERE {inserted_invalid};
            {check_message_order}
        END;
        CREATE TRIGGER IF NOT EXISTS timeline_page_delete AFTER DELETE ON timeline_rows BEGIN
            UPDATE timeline_page_state SET row_count = row_count - 1,
                search_ordered = (row_count = 1 OR search_ordered) WHERE id = 1;
            DELETE FROM timeline_invalid_page_rows WHERE position = old.position;
        END;
        CREATE TRIGGER IF NOT EXISTS timeline_page_update AFTER UPDATE ON timeline_rows BEGIN
            DELETE FROM timeline_invalid_page_rows WHERE position = old.position;
            INSERT INTO timeline_invalid_page_rows SELECT new.position WHERE {inserted_invalid};
            {check_message_order}
        END;"
    )
});

// Ordinary text rows don't enter these sparse indexes. Keep INVALID_ITEM
// aligned with valid_row; range validity is already tracked by the page schema.
const SPAN: &str = "json_extract(row_json,'$.seqEnd') - json_extract(row_json,'$.seqStart')";
const INVALID_ITEM: &str = "json_type(row_json,'$.seq') IS NOT 'integer'
    OR typeof(json_extract(row_json,'$.seq')) != 'integer' OR json_extract(row_json,'$.seq') <= 0
    OR json_type(row_json,'$.timestamp') IS NOT 'text' OR json_type(row_json,'$.item') IS NOT 'object'";
static PROJECTION_INDEXES: LazyLock<String> = LazyLock::new(|| {
    format!(
    "CREATE INDEX IF NOT EXISTS timeline_wide_spans ON timeline_rows(({SPAN})) WHERE ({SPAN}) > 0;
     CREATE INDEX IF NOT EXISTS timeline_invalid_items ON timeline_rows(position) WHERE {INVALID_ITEM};
     CREATE INDEX IF NOT EXISTS timeline_todos ON timeline_rows(position)
         WHERE json_extract(row_json, '$.item.type') = 'todo';"
)
});
// Handle up to eight exceptional spans separately so one long-lived tool
// cannot force every subsequent two-row page to examine the entire history.
static REGULAR_SPAN: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT COALESCE((SELECT ({SPAN}) FROM timeline_rows WHERE ({SPAN}) > 0
     ORDER BY ({SPAN}) DESC LIMIT 1 OFFSET 8), 0)"
    )
});
static EXCEPTIONAL_AFTER: LazyLock<String> = LazyLock::new(|| {
    format!(
    "SELECT p.position, json_extract(p.row_json,'$.seqStart'), json_extract(p.row_json,'$.seqEnd'),
            json_extract(p.row_json,'$.sourceSeqRanges')
     FROM (SELECT position FROM timeline_rows INDEXED BY timeline_wide_spans
           WHERE ({SPAN}) > 0 AND ({SPAN}) > ?1) AS e
     CROSS JOIN timeline_rows AS p INDEXED BY timeline_rows_page ON p.position=e.position
     WHERE p.position < ?2 AND json_extract(p.row_json,'$.seqEnd') >= ?3
           AND json_extract(p.row_json,'$.seqStart') <= ?4"
)
});
static HAS_INVALID_ITEM: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS(SELECT 1 FROM timeline_rows INDEXED BY timeline_invalid_items
     WHERE position < ?1 AND ({INVALID_ITEM}))"
    )
});

fn has_projection_indexes(connection: &Connection) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT count(*) = 3 FROM sqlite_schema WHERE type = 'index'
         AND name IN ('timeline_wide_spans','timeline_invalid_items','timeline_todos')",
        [],
        |row| row.get(0),
    )?)
}

fn has_page_schema(connection: &Connection) -> Result<bool> {
    let (complete, present): (bool, bool) = connection.query_row(
        "SELECT count(*) = 7, count(*) > 0 FROM sqlite_schema WHERE
        (type = 'table' AND name IN ('timeline_page_state', 'timeline_invalid_page_rows'))
        OR (type = 'index' AND name IN ('timeline_rows_end', 'timeline_rows_search'))
        OR (type = 'trigger' AND name IN ('timeline_page_insert', 'timeline_page_delete', 'timeline_page_update'))",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(!present || complete, "Invalid timeline page schema");
    Ok(complete)
}

/// An additive migration: no checkpoint rows, epoch, or certificate change.
fn upgrade_page_schema(connection: &mut Connection) -> Result<()> {
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !has_page_schema(&transaction)? {
        transaction.execute_batch(&PAGE_SCHEMA)?;
    }
    transaction.execute_batch(&PROJECTION_INDEXES)?;
    transaction.commit()?;
    Ok(())
}

/// Checkpoint projections are disposable; only the complete current schema is reusable.
fn current_schema(connection: &Connection, agent_id: &str) -> Result<bool> {
    let (current, metadata): (bool, bool) = connection.query_row(
        "SELECT count(*) = 9, COALESCE(max(type = 'table' AND name = 'timeline_metadata'), 0)
         FROM sqlite_schema WHERE
         (type = 'table' AND name IN ('timeline_metadata', 'timeline_rows', 'timeline_native_revision'))
         OR (type = 'index' AND name IN ('timeline_rows_page', 'timeline_rows_identity', 'timeline_rows_submitted'))
         OR (type = 'trigger' AND name IN ('timeline_revision_insert', 'timeline_revision_update', 'timeline_revision_delete'))",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if metadata && !current {
        let (version, stored_agent): (i64, String) = connection.query_row(
            "SELECT version, agent_id FROM timeline_metadata WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(version == 1, "Unsupported timeline database version");
        ensure!(
            stored_agent == agent_id,
            "Timeline checkpoint agent mismatch"
        );
    }
    Ok(current)
}

struct Header {
    epoch: String,
    next_seq: i64,
    min_seq: i64,
    has_tail: bool,
}

fn read_header(connection: &Connection, agent_id: &str) -> Result<Header> {
    let (version, stored_agent, epoch, next_seq, min_seq): (i64, String, String, i64, i64) =
        connection.query_row(READ_METADATA, [], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
    ensure!(
        matches!(version, 1..=4),
        "Unsupported timeline database version"
    );
    ensure!(
        stored_agent == agent_id,
        "Timeline checkpoint agent mismatch"
    );
    Ok(Header {
        epoch,
        next_seq,
        min_seq,
        has_tail: matches!(version, 2 | 4),
    })
}

pub(super) fn saved_epoch(path: &Path, agent_id: &str) -> Result<Option<String>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.execute_batch("BEGIN")?;
    if !current_schema(&connection, agent_id)? {
        return Ok(None);
    }
    read_header(&connection, agent_id).map(|header| Some(header.epoch))
}

/// Read-only callers treat an obsolete projection like an absent checkpoint.
pub(super) fn checkpoint_exists(path: &Path, agent_id: &str) -> Result<bool> {
    if !path.try_exists()? {
        return Ok(false);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    current_schema(&connection, agent_id)
}

#[derive(Debug)]
pub(super) struct Store {
    connection: Connection,
    path: PathBuf,
    agent_id: String,
    /// A saved reader's snapshot; it never writes.
    writable: bool,
    page_indexed: bool,
    projection_indexed: bool,
    text_tail: Option<TextTail>,
    /// Owns disposable replay storage; it never becomes a durable checkpoint.
    temporary: Option<tempfile::TempDir>,
}

impl Store {
    fn open(path: &Path, agent_id: &str) -> Result<Self> {
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        if !current_schema(&connection, agent_id)? {
            drop(connection);
            for suffix in ["-wal", "-shm", ""] {
                let mut file = path.as_os_str().to_os_string();
                file.push(suffix);
                match fs::remove_file(Path::new(&file)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            return create(path, agent_id, &Timeline::new()).map(|(store, _)| store);
        }
        let header = read_header(&connection, agent_id)?;
        let journal: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='timeline_text_tail')",
            [],
            |row| row.get(0),
        )?;
        if !journal {
            ensure!(!header.has_tail, "Missing timeline text tail");
            let transaction = connection.transaction()?;
            transaction.execute_batch(text_tail::SCHEMA)?;
            transaction.commit()?;
        }
        if !has_page_schema(&connection)? || !has_projection_indexes(&connection)? {
            upgrade_page_schema(&mut connection)?;
        }
        connection.execute_batch(TOOL_SCHEMA)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        Ok(Self {
            connection,
            path: path.to_owned(),
            agent_id: agent_id.to_owned(),
            writable: true,
            page_indexed: true,
            projection_indexed: true,
            text_tail: None,
            temporary: None,
        })
    }

    fn check_target(&self, path: &Path, agent_id: &str) -> Result<()> {
        ensure!(
            self.path == path && self.agent_id == agent_id,
            "Timeline storage target mismatch"
        );
        ensure!(self.writable, "Saved timeline snapshots are read-only");
        Ok(())
    }

    fn replace(&mut self, timeline: &Timeline) -> Result<Vec<u64>> {
        let transaction = self.connection.transaction()?;
        transaction.execute("DELETE FROM timeline_rows", [])?;
        let sizes = write_projection(&transaction, timeline)?;
        write_metadata(&transaction, timeline)?;
        transaction.commit()?;
        self.text_tail = None;
        Ok(sizes)
    }

    /// One stored row selected by `sql` with `params`, and its position.
    fn find(&self, sql: &str, params: impl rusqlite::Params) -> Result<Option<(usize, Value)>> {
        let mut found = self.find_preview(sql, params)?;
        if let Some((_, row)) = &mut found {
            restore_tool(&self.connection, row)?;
        }
        Ok(found)
    }

    fn find_preview(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Option<(usize, Value)>> {
        let mut found = find_row(&self.connection, sql, params)?;
        if let Some((position, row)) = &mut found {
            self.restore_text(*position, row)?;
        }
        Ok(found)
    }

    /// Stored rows before `end` in position order, filtered to at most two
    /// item `kinds` (none: every row), until `visit` returns false.
    fn scan(
        &self,
        end: usize,
        kinds: &[&str],
        visit: &mut dyn FnMut(Cow<'_, Value>) -> Result<bool>,
    ) -> Result<bool> {
        debug_assert!(kinds.len() <= 2);
        let mut statement;
        let mut rows = if kinds.is_empty() {
            statement = self.connection.prepare_cached(SCAN_ROWS)?;
            statement.query([end as i64])?
        } else {
            statement = self.connection.prepare_cached(SCAN_KINDS)?;
            statement.query(params![end as i64, kinds[0], kinds[kinds.len() - 1]])?
        };
        while let Some(row) = rows.next()? {
            let mut value = decode(row.get_ref(1)?.as_str()?)?;
            self.restore_text(usize::try_from(row.get::<_, i64>(0)?)?, &mut value)?;
            restore_tool(&self.connection, &mut value)?;
            if !visit(Cow::Owned(value))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn search_rows(
        &self,
        end: usize,
        cursor: i64,
        visit: &mut dyn FnMut(&Value) -> Result<bool>,
    ) -> Result<bool> {
        let sql = if self.page_indexed {
            let ordered = self
                .connection
                .prepare_cached("SELECT search_ordered FROM timeline_page_state WHERE id = 1")?
                .query_row([], |row| row.get::<_, bool>(0))?;
            if ordered {
                &*SEARCH_ROWS_ORDERED
            } else {
                // Sort only integer position keys when sequence order differs.
                &*SEARCH_ROWS
            }
        } else {
            SEARCH_ROWS_LEGACY
        };
        let mut statement = self.connection.prepare_cached(sql)?;
        let sealed = self.sealed_end(end);
        let mut rows = statement.query(params![sealed as i64, cursor])?;
        while let Some(row) = rows.next()? {
            if !visit(&decode(row.get_ref(0)?.as_str()?)?)? {
                return Ok(false);
            }
        }
        if let Some(tail) = self.text_tail
            && sealed < end
            && tail.end > cursor
            && let Some((_, row)) = self.find(
                LAST_OF_KIND,
                params![end as i64, "assistant_message", sealed as i64],
            )?
        {
            return visit(&row);
        }
        Ok(true)
    }
}

fn find_row(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Option<(usize, Value)>> {
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query(params)?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let position = usize::try_from(row.get::<_, i64>(0)?)?;
    Ok(Some((position, decode(row.get_ref(1)?.as_str()?)?)))
}

#[cfg(test)]
std::thread_local! {
    static ROW_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PAGE_METADATA_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn take_read_counts() -> (usize, usize) {
    (
        ROW_DECODES.with(|count| count.replace(0)),
        PAGE_METADATA_VISITS.with(|count| count.replace(0)),
    )
}

fn decode(encoded: &str) -> Result<Value> {
    #[cfg(test)]
    ROW_DECODES.with(|count| count.set(count.get() + 1));
    let mut row: Value = serde_json::from_str(encoded)?;
    ensure!(valid_row(&row), "Invalid timeline row");
    if row["item"]["type"] == "user_message" {
        crate::activity::fork::project_legacy(&mut row["item"]);
    }
    Ok(row)
}

fn check_page_position(row: &rusqlite::Row<'_>, position: usize) -> Result<()> {
    ensure!(
        row.get::<_, i64>(0)? == position as i64,
        "Invalid timeline row position"
    );
    Ok(())
}

fn read_page_metadata(row: &rusqlite::Row<'_>) -> Result<(i64, i64, Value)> {
    #[cfg(test)]
    PAGE_METADATA_VISITS.with(|count| count.set(count.get() + 1));
    let (Some(start), Some(end)) = (row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?)
    else {
        bail!("Invalid timeline row metadata");
    };
    let ranges = serde_json::from_str(
        row.get_ref(3)?
            .as_str()
            .context("Invalid timeline row metadata")?,
    )?;
    ensure!(
        valid_page_metadata(start, end, &ranges),
        "Invalid timeline row metadata"
    );
    Ok((start, end, ranges))
}

fn decode_page_row(store: &Store, row: &rusqlite::Row<'_>) -> Result<Value> {
    let metadata = read_page_metadata(row)?;
    let mut decoded = decode(row.get_ref(4)?.as_str()?)?;
    check_row_metadata(&decoded, metadata)?;
    store.restore_text(usize::try_from(row.get::<_, i64>(0)?)?, &mut decoded)?;
    Ok(decoded)
}

fn check_row_metadata(row: &Value, (start, end, ranges): (i64, i64, Value)) -> Result<()> {
    ensure!(
        row["seqStart"].as_i64() == Some(start)
            && row["seqEnd"].as_i64() == Some(end)
            && row["sourceSeqRanges"] == ranges,
        "Invalid timeline row metadata"
    );
    Ok(())
}

struct AfterCandidate {
    key: (i64, i64), // First qualifying source sequence, then display position.
    metadata: (i64, i64, Value),
}

impl Ord for AfterCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}
impl PartialOrd for AfterCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Eq for AfterCandidate {}
impl PartialEq for AfterCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

fn valid_page_metadata(start: i64, end: i64, ranges: &Value) -> bool {
    start > 0
        && end >= start
        && ranges.as_array().is_some_and(|ranges| {
            !ranges.is_empty()
                && ranges.iter().all(|range| {
                    matches!((range["startSeq"].as_i64(), range["endSeq"].as_i64()),
                (Some(a), Some(b)) if a >= start && b >= a && b <= end)
                })
        })
}

fn write_metadata(transaction: &Transaction<'_>, timeline: &Timeline) -> Result<()> {
    transaction.execute("DELETE FROM timeline_text_tail", [])?;
    write_header(transaction, timeline, None)?;
    write_revision(transaction, timeline.native_revision.as_ref())?;
    Ok(())
}

fn write_header(
    transaction: &Transaction<'_>,
    timeline: &Timeline,
    tail: Option<TextTail>,
) -> Result<()> {
    // Older daemons must reject partial rows, not serve them as complete.
    // Versions 3/4 are the corresponding 1/2 formats with journal references.
    let version = if tail.is_some() { 2 } else { 1 };
    let updated = transaction
        .prepare_cached(UPDATE_METADATA)?
        .execute(params![
            timeline.epoch,
            timeline.next_seq,
            timeline.min_seq,
            version
        ])?;
    ensure!(updated == 1, "Missing timeline metadata");
    Ok(())
}

fn write_revision(transaction: &Transaction<'_>, revision: Option<&Value>) -> Result<()> {
    transaction.execute("DELETE FROM timeline_native_revision", [])?;
    if let Some(revision) = revision {
        transaction.execute(
            "INSERT INTO timeline_native_revision VALUES (1, ?1)",
            [serde_json::to_string(revision)?],
        )?;
    }
    Ok(())
}

fn restore_tool(connection: &Connection, row: &mut Value) -> Result<()> {
    if row["item"]["type"] != "tool_call" || row["item"]["metadata"]["toolDetailDeferred"] != true {
        return Ok(());
    }
    // A preview never grants access. Only an entry written by the local
    // adapter for this exact checkpoint and sequence can authorize a read.
    let record: Option<String> = connection
        .prepare_cached(
            "SELECT t.record FROM timeline_omp_tools t JOIN timeline_metadata m
         ON t.agent_id = m.agent_id AND t.epoch = m.epoch
         WHERE t.seq = ?1 AND t.call_id = ?2 AND m.id = 1",
        )?
        .query_row(
            params![super::num(row, "seqEnd"), row["item"]["callId"].as_str()],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(record) = record
        && let Some(item) = serde_json::from_str::<ToolRecord>(&record)?.restore(&row["item"])
    {
        row["item"] = item;
    }
    // A moved or damaged source leaves the preview readable and marked, so a
    // detail request can report unavailability without breaking the page.
    Ok(())
}

fn store_row(
    connection: &Connection,
    statement: &mut rusqlite::Statement<'_>,
    timeline: &Timeline,
    position: usize,
    row: &Value,
) -> Result<u64> {
    let item = &row["item"];
    // Do not recheckpoint a transiently unavailable tool as if the preview
    // were its final result. The old transaction still has a usable locator.
    ensure!(
        item["type"] != "tool_call" || item["metadata"]["toolDetailDeferred"] != true,
        "Cannot replace history while a native tool result is unavailable"
    );
    if let Some(journal) = &timeline.tool_journal
        && item["type"] == "tool_call"
        && let Some(preview) = crate::agent::tool_details::preview(item)
        && let Some(record) = journal.record(item)
    {
        let preview = Timeline::with_item(row, preview);
        statement.execute(params![position as i64, serde_json::to_string(&preview)?])?;
        connection
            .prepare_cached(
                "INSERT INTO timeline_omp_tools(seq,call_id,agent_id,epoch,record)
             SELECT ?1,?2,agent_id,?3,?4 FROM timeline_metadata WHERE id = 1",
            )?
            .execute(params![
                super::num(row, "seqEnd"),
                item["callId"].as_str(),
                timeline.epoch,
                serde_json::to_string(&record)?
            ])?;
        // The resident copy still owns the whole result.
        return Ok(encoded_bytes(row));
    }
    let encoded = serde_json::to_string(row)?;
    statement.execute(params![position as i64, encoded])?;
    Ok(encoded.len() as u64)
}

/// Copies disk-backed projections one row at a time; sizes describe only the
/// resident tail, just as they do after a normal bounded load.
fn write_projection(transaction: &Transaction<'_>, timeline: &Timeline) -> Result<Vec<u64>> {
    let mut statement = transaction.prepare_cached(UPSERT_ROW)?;
    let mut sizes = Vec::with_capacity(timeline.rows.len());
    let mut position = 0usize;
    timeline.scan(&[], |row| {
        let size = store_row(
            transaction,
            &mut statement,
            timeline,
            position,
            row.as_ref(),
        )?;
        if position >= timeline.base {
            sizes.push(size);
        }
        position += 1;
        Ok(true)
    })?;
    Ok(sizes)
}

/// Rows are contiguous from position 0: the stored count.
fn row_count(connection: &Connection, page_indexed: bool) -> Result<usize> {
    let sql = if page_indexed {
        "SELECT row_count, (SELECT MAX(position) FROM timeline_rows)
         FROM timeline_page_state WHERE id = 1"
    } else {
        "SELECT COUNT(*), MAX(position) FROM timeline_rows"
    };
    let (count, last): (i64, Option<i64>) =
        connection.query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
    ensure!(
        last.unwrap_or(-1) == count - 1,
        "Invalid timeline row position"
    );
    Ok(usize::try_from(count)?)
}

// Build the complete initial database off to the side, so a failed creation
// never leaves a partial database behind.
fn create(path: &Path, agent_id: &str, timeline: &Timeline) -> Result<(Store, Vec<u64>)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let file = tempfile::NamedTempFile::new_in(parent)?;
    let mut connection = Connection::open(file.path())?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    let transaction = connection.transaction()?;
    transaction.execute_batch(
        "CREATE TABLE timeline_metadata (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            version INTEGER NOT NULL,
            agent_id TEXT NOT NULL,
            epoch TEXT NOT NULL,
            next_seq INTEGER NOT NULL CHECK(next_seq > 0),
            min_seq INTEGER NOT NULL CHECK(min_seq >= 0)
        );
        CREATE TABLE timeline_rows (
            position INTEGER PRIMARY KEY CHECK(position >= 0),
            row_json TEXT NOT NULL
        );",
    )?;
    transaction.execute(
        "INSERT INTO timeline_metadata VALUES (1, 1, ?1, ?2, ?3, ?4)",
        params![
            agent_id,
            timeline.epoch,
            timeline.next_seq,
            timeline.min_seq
        ],
    )?;
    transaction.execute_batch(CREATE_PAGE_INDEX)?;
    for (_, sql) in LOOKUP_INDEXES.iter() {
        transaction.execute_batch(sql)?;
    }
    transaction.execute_batch(TOOL_SCHEMA)?;
    let sizes = write_projection(&transaction, timeline)?;
    write_header(&transaction, timeline, None)?;
    transaction.execute_batch(&PAGE_SCHEMA)?;
    transaction.execute_batch(&PROJECTION_INDEXES)?;
    transaction.execute_batch(REVISION_SCHEMA)?;
    transaction.execute_batch(text_tail::SCHEMA)?;
    write_revision(&transaction, timeline.native_revision.as_ref())?;
    transaction.commit()?;
    drop(connection);
    file.as_file().sync_all()?;
    file.persist_noclobber(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok((Store::open(path, agent_id)?, sizes))
}

/// `path` names the SQLite database. An absent database is an empty timeline;
/// it is created on the first commit. Only the bounded recent tail is read;
/// older rows are read on demand.
pub(super) fn load(path: &Path, agent_id: &str) -> Result<Timeline> {
    hydrate(path, agent_id, true).map(|(timeline, _)| timeline)
}

/// Serialized JSON length of a row: the stored size, without allocating it.
pub(super) fn encoded_bytes(row: &(impl serde::Serialize + ?Sized)) -> u64 {
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len() as u64;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, row).expect("JSON value serializes");
    count.0
}

fn valid_row(row: &Value) -> bool {
    row["seq"].as_i64().is_some_and(|seq| seq > 0)
        && row["item"].is_object()
        && row["timestamp"].is_string()
        && matches!((row["seqStart"].as_i64(), row["seqEnd"].as_i64()),
            (Some(start), Some(end)) if valid_page_metadata(start, end, &row["sourceSeqRanges"]))
}

/// Every row of the checkpoint, plus the stored JSON bytes of the hydrated
/// rows. Provider child timelines bound their residency as whole timelines.
pub(super) fn load_measured(path: &Path, agent_id: &str) -> Result<(Timeline, u64)> {
    hydrate(path, agent_id, false)
}

/// Reads rows newest first: all of them, or the bounded resident tail.
fn hydrate(path: &Path, agent_id: &str, bounded: bool) -> Result<(Timeline, u64)> {
    let mut timeline = Timeline::new();
    timeline.bounded = bounded;
    if !path.try_exists()? {
        return Ok((timeline, 0));
    }
    let mut store = Store::open(path, agent_id)?;
    let transaction = store.connection.transaction()?;
    let header = read_header(&transaction, agent_id)?;
    timeline.epoch = header.epoch;
    timeline.next_seq = header.next_seq;
    timeline.min_seq = header.min_seq;
    let encoded: Option<String> = transaction
        .query_row(
            "SELECT revision_json FROM timeline_native_revision WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    timeline.native_revision = encoded.and_then(|encoded| serde_json::from_str(&encoded).ok());
    let count = row_count(&transaction, true)?;
    if header.has_tail {
        store.text_tail = Some(TextTail::load(&transaction, count, header.next_seq)?);
    }
    let mut bytes = 0;
    {
        let mut statement = transaction
            .prepare("SELECT position, row_json FROM timeline_rows ORDER BY position DESC")?;
        let mut rows = statement.query([])?;
        while !bounded || timeline.rows.len() < RESIDENT_ROWS {
            let Some(row) = rows.next()? else {
                break;
            };
            ensure!(
                row.get::<_, i64>(0)? == count as i64 - 1 - timeline.rows.len() as i64,
                "Invalid timeline row position"
            );
            let encoded = row.get_ref(1)?.as_str()?;
            let size = encoded.len() as u64;
            if bounded && !timeline.rows.is_empty() && bytes + size > RESIDENT_BYTES {
                break;
            }
            let mut value = decode(encoded)?;
            if value["item"]["metadata"]["toolDetailDeferred"] == true {
                if bounded {
                    break;
                }
                restore_tool(&transaction, &mut value)?;
            }
            let size = if timeline.rows.is_empty()
                && let Some(tail) = store.text_tail
            {
                tail.restore(&transaction, &mut value)?;
                encoded_bytes(&value)
            } else {
                size
            };
            timeline.rows.push(value);
            timeline.sizes.push(size);
            bytes += size;
        }
    }
    timeline.base = count - timeline.rows.len();
    if timeline.base > 0 {
        let end: Option<i64> =
            transaction.query_row(STORED_SEQ_END, [timeline.base as i64], |row| row.get(0))?;
        timeline.evicted_seq_end = end.context("Invalid timeline row metadata")?;
    }
    transaction.commit()?;
    timeline.rows.reverse();
    timeline.sizes.reverse();
    for (offset, row) in timeline.rows.iter().enumerate() {
        let position = timeline.base + offset;
        if let Some(id) = super::identity(row) {
            timeline.identities.insert(id, position);
        }
        if row["item"]["type"] == "user_message"
            && let Some(id) = row["item"]["clientMessageId"]
                .as_str()
                .filter(|id| !id.is_empty())
        {
            timeline.submitted.entry(id.to_owned()).or_insert(position);
        }
    }
    timeline.storage = Some(store);
    Ok((timeline, bytes))
}

/// An existing checkpoint as one read-only snapshot: header only, no rows resident.
pub(super) fn open_saved(path: &Path, agent_id: &str) -> Result<Timeline> {
    ensure!(
        path.try_exists()?,
        "Timeline database missing: {}",
        path.display()
    );
    let open_snapshot = || -> Result<Connection> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // Every later read through this handle sees the same committed state.
        connection.execute_batch("BEGIN")?;
        ensure!(
            current_schema(&connection, agent_id)?,
            "Timeline checkpoint schema is obsolete"
        );
        Ok(connection)
    };
    let mut connection = open_snapshot()?;
    let mut page_indexed = has_page_schema(&connection)?;
    let mut projection_indexed = has_projection_indexes(&connection)?;
    if !page_indexed || !projection_indexed {
        // Upgrade opportunistically; a read-only or locked checkpoint remains
        // readable with the original page selector.
        read_header(&connection, agent_id)?;
        drop(connection);
        let _ = (|| -> Result<()> {
            let mut writer = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            writer.busy_timeout(std::time::Duration::ZERO)?;
            upgrade_page_schema(&mut writer)
        })();
        connection = open_snapshot()?;
        page_indexed = has_page_schema(&connection)?;
        projection_indexed = has_projection_indexes(&connection)?;
    }
    let header = read_header(&connection, agent_id)?;
    let count = row_count(&connection, page_indexed)?;
    let text_tail = header
        .has_tail
        .then(|| TextTail::load(&connection, count, header.next_seq))
        .transpose()?;
    let mut timeline = Timeline::new();
    timeline.epoch = header.epoch;
    timeline.next_seq = header.next_seq;
    timeline.min_seq = header.min_seq;
    timeline.base = count;
    timeline.evicted_seq_end = i64::MAX;
    timeline.storage = Some(Store {
        connection,
        path: path.to_owned(),
        agent_id: agent_id.to_owned(),
        writable: false,
        page_indexed,
        projection_indexed,
        text_tail,
        temporary: None,
    });
    Ok(timeline)
}

/// One page of a stored timeline without hydrating it.
pub(super) fn fetch_page(path: &Path, agent_id: &str, options: &Value) -> Result<Value> {
    open_saved(path, agent_id)?.page(options)
}

impl Timeline {
    pub(in crate::agent) fn set_tool_journal(&mut self, journal: Option<ToolJournal>) {
        self.tool_journal = journal;
    }

    /// A private projection database with the normal bounded resident tail.
    /// Source-event writes are disposable: no WAL or fsync until final commit.
    pub(in crate::agent) fn history_stage() -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.sqlite3");
        let mut timeline = Self::new();
        let (mut store, sizes) = create(&path, "history-stage", &timeline)?;
        store.connection.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
             PRAGMA cache_size=-4096; PRAGMA temp_store=FILE;",
        )?;
        store.temporary = Some(directory);
        timeline.storage = Some(store);
        timeline.sizes = sizes;
        timeline.bounded = true;
        Ok(timeline)
    }

    pub(in crate::agent) fn append_history_item(
        &mut self,
        item: Value,
        options: &Value,
    ) -> Result<()> {
        let row = self.source_row(item, options);
        project_row(self, row, None)
    }

    /// Reprojects canonical rows during reconciliation without inventing source
    /// sequence numbers. Only the affected row and bounded tail are resident.
    pub(super) fn append_history_row(&mut self, row: Value) -> Result<()> {
        let next = self.next_seq;
        project_row(self, row, None)?;
        self.next_seq = next;
        Ok(())
    }

    pub(super) fn history_row(&self, position: usize) -> Result<Cow<'_, Value>> {
        if position >= self.base {
            return self
                .rows
                .get(position - self.base)
                .map(Cow::Borrowed)
                .context("Missing history row");
        }
        self.store()?
            .find(ROW_AT, [position as i64])?
            .map(|(_, row)| Cow::Owned(row))
            .context("Missing history row")
    }

    /// Copies the disposable projection into the real checkpoint atomically.
    /// Do not retarget the in-memory timeline until its transaction commits.
    pub(in crate::agent) fn commit_history(&mut self, path: &Path, agent_id: &str) -> Result<()> {
        if !path.try_exists()? {
            let (destination, sizes) = create(path, agent_id, self)?;
            self.storage = Some(destination);
            self.sizes = sizes;
            self.storage_dirty = false;
            return Ok(());
        }
        let mut destination = Store::open(path, agent_id)?;
        let transaction = destination.connection.transaction()?;
        transaction.execute("DELETE FROM timeline_rows", [])?;
        let sizes = write_projection(&transaction, self)?;
        write_metadata(&transaction, self)?;
        transaction.commit()?;
        self.storage = Some(destination);
        self.sizes = sizes;
        self.storage_dirty = false;
        Ok(())
    }

    fn store(&self) -> Result<&Store> {
        self.storage.as_ref().context("Timeline storage missing")
    }

    /// One page with exactly the selection of a fully resident timeline.
    /// Bounded pages use indexed ranges whenever the checkpoint is current.
    /// Other modes select from metadata-only stubs.
    pub fn page(&self, options: &Value) -> Result<Value> {
        let mut page = self.page_rows(options)?;
        if options["lazyToolDetails"] != true
            && let Some(store) = &self.storage
        {
            for row in page["rows"].as_array_mut().expect("page rows") {
                restore_tool(&store.connection, row)?;
            }
        }
        if options["includeTaskSnapshot"] == true
            && page["hasOlder"] == true
            && (page["direction"] == "tail" || page["reset"] == true)
            && !page["rows"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["item"]["type"] == "todo"))
            && let Some(todo) = self.latest_todo()?
        {
            // Do not insert an older row into the page: it would claim coverage of the gap.
            page["latestTodo"] = todo;
        }
        Ok(page)
    }

    fn latest_todo(&self) -> Result<Option<Value>> {
        if let Some(row) = self
            .rows
            .iter()
            .rev()
            .find(|row| row["item"]["type"] == "todo")
        {
            return Ok(Some(json!({"seqEnd":row["seqEnd"],"item":row["item"]})));
        }
        if self.base == 0 {
            return Ok(None);
        }
        let stored = self.store()?.find(
            "SELECT position, row_json FROM timeline_rows WHERE position < ?1
             AND json_extract(row_json, '$.item.type') = 'todo' ORDER BY position DESC LIMIT 1",
            [self.base as i64],
        )?;
        Ok(stored.map(|(_, mut row)| {
            let mut snapshot = json!({"seqEnd":row["seqEnd"]});
            snapshot["item"] = row["item"].take();
            snapshot
        }))
    }

    fn page_rows(&self, options: &Value) -> Result<Value> {
        if self.base == 0 {
            return Ok(self.fetch_resident(options));
        }
        if let Some(page) = self.resident_page(options) {
            return Ok(page);
        }
        let store = self.store()?;
        let request = self.page_request(options);
        if !self.storage_dirty && store.page_indexed && request.limit > 0 {
            match request.mode {
                "before" => return self.saved_before(store, &request),
                "after" => return self.saved_after(store, &request),
                _ => return self.saved_tail(store, &request),
            }
        }
        let mut stubs = Timeline::new();
        stubs.epoch = self.epoch.clone();
        stubs.next_seq = self.next_seq;
        stubs.min_seq = self.min_seq;
        stubs.rows.reserve(self.len());
        {
            let mut statement = store.connection.prepare_cached(STORED_PAGE_METADATA)?;
            let mut rows = statement.query([self.base as i64])?;
            while let Some(row) = rows.next()? {
                let position = stubs.rows.len();
                check_page_position(row, position)?;
                let (start, end, ranges) = store.page_metadata(row)?;
                stubs.rows.push(json!({"seqStart":start,"seqEnd":end,
                    "sourceSeqRanges":ranges,"position":position}));
            }
        }
        ensure!(
            stubs.rows.len() == self.base,
            "Invalid timeline row position"
        );
        for (offset, row) in self.rows.iter().enumerate() {
            stubs
                .rows
                .push(json!({"seqStart":row["seqStart"],"seqEnd":row["seqEnd"],
                "sourceSeqRanges":row["sourceSeqRanges"],"position":self.base + offset}));
        }
        let mut page = stubs.fetch_resident(options);
        for stub in page["rows"].as_array_mut().expect("page rows") {
            let position = stub["position"].as_u64().expect("stub position") as usize;
            if position >= self.base {
                *stub = Self::page_row(
                    &self.rows[position - self.base],
                    options["lazyToolDetails"] == true,
                );
                continue;
            }
            let (_, row) = store
                .find_preview(ROW_AT, [position as i64])?
                .context("Missing timeline row")?;
            for field in ["seqStart", "seqEnd", "sourceSeqRanges"] {
                ensure!(row[field] == stub[field], "Invalid timeline row metadata");
            }
            *stub = row;
        }
        Ok(page)
    }

    fn check_saved_page_metadata(&self, store: &Store) -> Result<()> {
        let (invalid_metadata, negative_position): (bool, bool) = store
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM timeline_invalid_page_rows WHERE position < ?1),
                        EXISTS(SELECT 1 FROM timeline_rows WHERE position < 0)",
            )?
            .query_row([self.base as i64], |row| Ok((row.get(0)?, row.get(1)?)))?;
        ensure!(!invalid_metadata, "Invalid timeline row metadata");
        // With nonnegative positions, the saved row count and maximum
        // position already checked on open prove there are no position gaps.
        ensure!(!negative_position, "Invalid timeline row position");
        Ok(())
    }

    fn saved_before(&self, store: &Store, request: &super::PageRequest<'_>) -> Result<Value> {
        self.check_saved_page_metadata(store)?;
        let max = self.next_seq - 1;
        let end = super::before_end(max, request.cursor);
        if end < self.min_seq {
            return Ok(self.page_response(request, Vec::new(), None, None, false, end < max));
        }

        let limit = i64::try_from(request.limit).unwrap_or(i64::MAX);
        let mut oldest = self.len() as i64;
        let mut selected = Vec::new();
        let mut statement = store.connection.prepare_cached(STORED_BEFORE_ROWS)?;
        let mut rows = statement.query(params![oldest, end, limit])?;
        while let Some(row) = rows.next()? {
            oldest = row.get(0)?;
            selected.push(decode_page_row(store, row)?);
        }
        let older = selected.len() == request.limit
            && oldest > 0
            && store
                .connection
                .prepare_cached(STORED_BEFORE_OLDER)?
                .query_row(params![oldest, end], |row| row.get::<_, bool>(0))?;
        selected.reverse();
        let start = selected.first().map(|row| super::num(row, "seqStart"));
        Ok(self.page_response(request, selected, start, Some(end), older, end < max))
    }

    fn saved_after(&self, store: &Store, request: &super::PageRequest<'_>) -> Result<Value> {
        self.check_saved_page_metadata(store)?;
        let (min, max) = (self.min_seq, self.next_seq - 1);
        let start = super::after_start(min, request.cursor);
        if start > max {
            return Ok(self.page_response(request, Vec::new(), None, None, start > min, false));
        }

        let mut selected = BinaryHeap::<AfterCandidate>::new();
        let consider =
            |heap: &mut BinaryHeap<AfterCandidate>, row: &rusqlite::Row<'_>| -> Result<()> {
                let position = row.get(0)?;
                let metadata = store.page_metadata(row)?;
                let Some(first) = super::after_key(&metadata.2, start, max) else {
                    return Ok(());
                };
                let candidate = AfterCandidate {
                    key: (first, position),
                    metadata,
                };
                if heap.len() < request.limit {
                    heap.push(candidate);
                } else if let Some(mut worst) = heap.peek_mut()
                    && candidate < *worst
                {
                    *worst = candidate;
                }
                Ok(())
            };
        // The base row's indexed end can predate the cursor. Consider the
        // open run separately, just like an exceptional span.
        let sealed = store.sealed_end(self.len()) as i64;
        if sealed < self.len() as i64 {
            let mut statement = store.connection.prepare_cached(
                "SELECT position, json_extract(row_json, '$.seqStart'),
                        json_extract(row_json, '$.seqEnd'), json_extract(row_json, '$.sourceSeqRanges')
                 FROM timeline_rows INDEXED BY timeline_rows_page WHERE position = ?1",
            )?;
            let mut rows = statement.query([sealed])?;
            consider(
                &mut selected,
                rows.next()?.context("Missing timeline text row")?,
            )?;
        }
        let span: Option<i64> = if store.projection_indexed {
            let width = store
                .connection
                .prepare_cached(&REGULAR_SPAN)?
                .query_row([], |r| r.get(0))?;
            let mut statement = store.connection.prepare_cached(&EXCEPTIONAL_AFTER)?;
            let mut rows = statement.query(params![width, sealed, start, max])?;
            while let Some(row) = rows.next()? {
                consider(&mut selected, row)?;
            }
            Some(width)
        } else {
            None
        };
        let mut statement = store.connection.prepare_cached(STORED_AFTER_CANDIDATES)?;
        let mut candidates = statement.query(params![start, sealed, max])?;
        while let Some(row) = candidates.next()? {
            if let Some(span) = span {
                let end: i64 = row.get(2)?;
                let position: i64 = row.get(0)?;
                // End/position order makes this a monotone lower bound on the
                // first qualifying source range, even for disordered range lists.
                if selected.len() == request.limit
                    && (end.saturating_sub(span), position) >= selected.peek().unwrap().key
                {
                    break;
                }
                if end - row.get::<_, i64>(1)? > span {
                    continue; // Already considered by the exceptional-span query.
                }
            }
            consider(&mut selected, row)?;
        }
        let mut selected = selected.into_vec();
        selected.sort_unstable_by_key(|row| row.key.1);
        let mut rows = Vec::with_capacity(selected.len());
        for candidate in selected {
            let (_, row) = store
                .find_preview(ROW_AT, [candidate.key.1])?
                .context("Missing timeline row")?;
            check_row_metadata(&row, candidate.metadata)?;
            rows.push(row);
        }
        let end = super::after_end(&rows, start, max);
        Ok(self.page_response(
            request,
            rows,
            end.map(|_| start),
            end,
            start > min,
            end.is_some_and(|e| e < max),
        ))
    }

    fn saved_tail(&self, store: &Store, request: &super::PageRequest<'_>) -> Result<Value> {
        self.check_saved_page_metadata(store)?;

        let mut start_at = store.connection.prepare_cached(STORED_PAGE_START)?;
        let mut stored_start = |position: usize| -> Result<i64> {
            #[cfg(test)]
            PAGE_METADATA_VISITS.with(|count| count.set(count.get() + 1));
            Ok(start_at.query_row([position as i64], |row| row.get(0))?)
        };
        let mut begin = self.len().saturating_sub(request.limit);
        let mut start = stored_start(begin)?;
        let mut previous_overlap = store.connection.prepare_cached(STORED_PREVIOUS_OVERLAP)?;
        let mut probes = 0;
        while begin > 0
            && probes < OVERLAP_PROBES
            && let Some(position) = previous_overlap
                .query_row(params![start, begin as i64], |row| {
                    row.get::<_, Option<i64>>(0)
                })?
        {
            begin = usize::try_from(position)?;
            start = stored_start(begin)?;
            probes += 1;
        }
        if probes == OVERLAP_PROBES {
            // The probes' walk in one pass: the nearest earlier row ending at or
            // after the window's start extends the window to that row.
            let mut bounds = store.connection.prepare_cached(STORED_BOUNDS_BEFORE)?;
            let mut rows = bounds.query([begin as i64])?;
            while let Some(row) = rows.next()? {
                #[cfg(test)]
                PAGE_METADATA_VISITS.with(|count| count.set(count.get() + 1));
                let (Some(row_start), Some(row_end)) =
                    (row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?)
                else {
                    bail!("Invalid timeline row metadata");
                };
                if row_end >= start {
                    begin = usize::try_from(row.get::<_, i64>(0)?)?;
                    start = row_start;
                }
            }
        }

        let mut selected = Vec::with_capacity(self.len() - begin);
        let mut statement = store.connection.prepare_cached(STORED_TAIL_ROWS)?;
        let mut rows = statement.query(params![begin as i64, self.len() as i64])?;
        while let Some(row) = rows.next()? {
            check_page_position(row, self.len() - 1 - selected.len())?;
            selected.push(decode_page_row(store, row)?);
        }
        ensure!(
            selected.len() == self.len() - begin,
            "Invalid timeline row position"
        );
        selected.reverse();
        Ok(self.page_response(
            request,
            selected,
            Some(start),
            Some(self.next_seq - 1),
            begin > 0,
            false,
        ))
    }

    pub(super) fn search_rows(
        &self,
        cursor: i64,
        mut visit: impl FnMut(&Value) -> Result<bool>,
    ) -> Result<()> {
        if self.base > 0 && !self.store()?.search_rows(self.base, cursor, &mut visit)? {
            return Ok(());
        }
        for row in &self.rows {
            if super::num(row, "seqEnd") > cursor
                && matches!(
                    super::kind(&row["item"]),
                    "user_message" | "assistant_message"
                )
                && !visit(row)?
            {
                break;
            }
        }
        Ok(())
    }

    /// Resume needs child logs but must not read every other tool result.
    pub(super) fn visit_subagent_cards(&self, mut visit: impl FnMut(&Value)) -> Result<()> {
        if self.base > 0 {
            let store = self.store()?;
            let mut statement = store.connection.prepare_cached(
                "SELECT row_json FROM timeline_rows WHERE position < ?1
                 AND json_extract(row_json,'$.item.type') = 'tool_call'
                 AND json_extract(row_json,'$.item.detail.type') = 'sub_agent' ORDER BY position",
            )?;
            let mut rows = statement.query([self.base as i64])?;
            while let Some(row) = rows.next()? {
                let mut row = decode(row.get_ref(0)?.as_str()?)?;
                restore_tool(&store.connection, &mut row)?;
                visit(&row["item"]);
            }
        }
        for row in &self.rows {
            let item = &row["item"];
            if item["type"] == "tool_call" && item["detail"]["type"] == "sub_agent" {
                visit(item);
            }
        }
        Ok(())
    }

    /// Visits rows in position order, stored rows before the resident tail,
    /// until `visit` returns false. `kinds` (at most two item types) filters
    /// the rows; empty visits every row. Stored rows are decoded one at a time.
    pub(crate) fn scan(
        &self,
        kinds: &[&str],
        mut visit: impl FnMut(Cow<'_, Value>) -> Result<bool>,
    ) -> Result<()> {
        if self.base > 0 && !self.store()?.scan(self.base, kinds, &mut visit)? {
            return Ok(());
        }
        for row in &self.rows {
            if (kinds.is_empty() || kinds.iter().any(|kind| *kind == super::kind(&row["item"])))
                && !visit(Cow::Borrowed(row))?
            {
                break;
            }
        }
        Ok(())
    }

    /// Return the projected count without hiding structural errors in evicted
    /// items. On old, read-only schemas the decoder is still authoritative.
    pub(in crate::agent) fn checked_len(&self) -> Result<usize> {
        if self.base > 0 {
            let store = self.store()?;
            if store.projection_indexed && store.page_indexed {
                self.check_saved_page_metadata(store)?;
                let invalid: bool = store
                    .connection
                    .prepare_cached(&HAS_INVALID_ITEM)?
                    .query_row([self.base as i64], |row| row.get(0))?;
                ensure!(!invalid, "Invalid timeline row");
            } else {
                store.scan(self.base, &[], &mut |_| Ok(true))?;
            }
        }
        Ok(self.len())
    }

    /// Validate the entire boundary even if only a few recent entries will fit.
    pub(crate) fn fork_count(&self, through: Option<i64>) -> Result<usize> {
        let Some(seq) = through else {
            return self.checked_len();
        };
        let (mut count, mut exact, mut crossed) = (0, false, false);
        let mut legacy = None;
        if self.base > 0 {
            let store = self.store()?;
            if store.page_indexed && store.projection_indexed {
                self.checked_len()?;
                let sealed = store.sealed_end(self.base) as i64;
                (count, exact, crossed) = store
                    .connection
                    .prepare_cached(FORK_BOUNDS)?
                    .query_row(params![sealed, seq], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?;
                if let Some(tail) = store.text_tail
                    && sealed < self.base as i64
                {
                    let start: i64 =
                        store
                            .connection
                            .query_row(STORED_PAGE_START, [sealed], |r| r.get(0))?;
                    count += i64::from(tail.end <= seq);
                    exact |= tail.end == seq;
                    crossed |= start <= seq && tail.end > seq;
                }
            } else {
                legacy = Some(store);
            }
        }
        let mut observe = |row: &Value| {
            let end = super::num(row, "seqEnd");
            count += i64::from(end <= seq);
            exact |= end == seq;
            crossed |= end > seq && super::num(row, "seqStart") <= seq;
        };
        if let Some(store) = legacy {
            store.scan(self.base, &[], &mut |row| {
                observe(&row);
                Ok(true)
            })?;
        }
        self.rows.iter().for_each(observe);
        ensure!(exact, "Selected timeline position is no longer available.");
        ensure!(
            !crossed,
            "This checkpoint changed after it was created. Fork from a later completed response instead."
        );
        Ok(usize::try_from(count)?)
    }

    /// Newest display positions first; skip later bodies at the page index.
    pub(crate) fn scan_fork_rows(
        &self,
        through: Option<i64>,
        mut visit: impl FnMut(&Value) -> Result<bool>,
    ) -> Result<()> {
        let end = through.unwrap_or(i64::MAX);
        for row in self.rows.iter().rev() {
            if super::num(row, "seqEnd") <= end && !visit(row)? {
                return Ok(());
            }
        }
        if self.base == 0 {
            return Ok(());
        }
        let store = self.store()?;
        let sealed = store.sealed_end(self.base);
        if let Some(tail) = store.text_tail
            && sealed < self.base
            && tail.end <= end
            && !visit(self.history_row(sealed)?.as_ref())?
        {
            return Ok(());
        }
        let sealed = sealed as i64;
        let mut statement;
        let mut rows = if through.is_some() && store.page_indexed {
            statement = store.connection.prepare_cached(FORK_BEFORE)?;
            statement.query(params![sealed, end])?
        } else {
            statement = store.connection.prepare_cached(FORK_ROWS)?;
            statement.query([sealed])?
        };
        while let Some(row) = rows.next()? {
            let mut row = decode(row.get_ref(0)?.as_str()?)?;
            restore_tool(&store.connection, &mut row)?;
            if super::num(&row, "seqEnd") <= end && !visit(&row)? {
                break;
            }
        }
        Ok(())
    }

    /// Every row of the history.
    pub fn all_rows(&self) -> Result<Vec<Value>> {
        let mut rows = Vec::with_capacity(self.len());
        self.scan(&[], |row| {
            rows.push(row.into_owned());
            Ok(true)
        })?;
        Ok(rows)
    }

    /// Every item of the history.
    pub fn all_items(&self) -> Result<Vec<Value>> {
        let mut items = Vec::with_capacity(self.len());
        self.scan(&[], |row| {
            items.push(match row {
                Cow::Owned(mut row) => row["item"].take(),
                Cow::Borrowed(row) => row["item"].clone(),
            });
            Ok(true)
        })?;
        Ok(items)
    }

    /// The first row of item `kinds` matching `predicate`.
    pub fn find_row(
        &self,
        kinds: &[&str],
        predicate: impl Fn(&Value) -> bool,
    ) -> Result<Option<Value>> {
        let mut found = None;
        self.scan(kinds, |row| {
            if predicate(&row) {
                found = Some(row.into_owned());
                return Ok(false);
            }
            Ok(true)
        })?;
        Ok(found)
    }

    /// The item of the row holding the latest sequence number.
    pub fn last_item(&self) -> Result<Option<Value>> {
        let seq = self.next_seq - 1;
        if self.base > 0
            && let Some(tail) = self.store()?.text_tail
            && tail.position < self.base
        {
            let mut row = self.history_row(tail.position)?.into_owned();
            return Ok(Some(row["item"].take()));
        }
        if self.base > 0
            && self.evicted_seq_end >= seq
            && let Some((_, row)) = self
                .store()?
                .find(ENDING_AT, params![self.base as i64, seq])?
        {
            return Ok(Some(row["item"].clone()));
        }
        Ok(self
            .rows
            .iter()
            .find(|row| super::num(row, "seqEnd") == seq)
            .map(|row| row["item"].clone()))
    }

    /// The text of the latest assistant message row, if it has text.
    pub fn last_assistant_message(&self) -> Result<Option<String>> {
        self.last_assistant_message_from(0)
    }

    pub(in crate::agent) fn last_assistant_message_from(
        &self,
        start: usize,
    ) -> Result<Option<String>> {
        // A tool or steering prompt can separate the request's closing
        // accounting suffix from its already published answer.
        let usage_only = |item: &Value| {
            item.get("ompRequest").is_some()
                && item["text"]
                    .as_str()
                    .is_some_and(|text| text.trim_start().is_empty())
        };
        // The answer belongs to the latest prompt's turn: an earlier turn's
        // reply must not stand in for one that wrote only accounting.
        let resident_prompt = self
            .rows
            .iter()
            .rev()
            .find(|row| row["item"]["type"] == "user_message");
        let stored_prompt = match resident_prompt {
            None if self.base > 0 => self
                .store()?
                .find(
                    LAST_OF_KIND,
                    params![self.base as i64, "user_message", 0i64],
                )?
                .map(|(_, row)| row),
            _ => None,
        };
        let turn = resident_prompt
            .or(stored_prompt.as_ref())
            .and_then(|row| row["turnId"].as_str());
        let other_turn =
            |row: &Value| turn.is_some_and(|turn| row["turnId"].as_str() != Some(turn));
        if let Some(row) = self
            .rows
            .get(start.saturating_sub(self.base)..)
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|row| {
                row["item"]["type"] == "assistant_message"
                    && (other_turn(row) || !usage_only(&row["item"]))
            })
        {
            if other_turn(row) {
                return Ok(None);
            }
            return Ok(row["item"]["text"].as_str().map(str::to_owned));
        }
        let mut end = self.base;
        while start < end {
            let Some((position, mut row)) = self.store()?.find(
                LAST_OF_KIND,
                params![end as i64, "assistant_message", start as i64],
            )?
            else {
                break;
            };
            if other_turn(&row) {
                return Ok(None);
            }
            if !usage_only(&row["item"]) {
                return Ok(match row["item"]["text"].take() {
                    Value::String(text) => Some(text),
                    _ => None,
                });
            }
            end = position;
        }
        Ok(None)
    }

    /// A retained card can predate the incremental sync window. A page reset
    /// would fetch an unrelated tail, so resolve its exact source instead.
    pub(in crate::agent) fn tool_detail(
        &self,
        epoch: &str,
        seq: i64,
        call: &str,
    ) -> Result<Option<Value>> {
        if self.epoch != epoch || seq < 1 {
            return Ok(None);
        }
        if let Some(row) = self.rows.iter().rev().find(|row| {
            row["item"]["type"] == "tool_call"
                && row["item"]["callId"] == call
                && super::after_key(&row["sourceSeqRanges"], seq, seq).is_some()
        }) {
            return Ok(Some(row["item"].clone()));
        }
        if self.base == 0 {
            return Ok(None);
        }
        Ok(self
            .store()?
            .find(&FIND_TOOL, params![call, self.base as i64, seq])?
            .map(|(_, mut row)| row["item"].take()))
    }

    /// The first user row submitted with client message `id`.
    pub fn submitted_user_message(&self, id: &str) -> Result<Option<Value>> {
        if let Some((_, row)) = self.stored_submission(id)? {
            return Ok(Some(row));
        }
        Ok(self
            .submitted
            .get(id)
            .map(|&position| self.rows[position - self.base].clone()))
    }

    /// The first stored, non-resident submission of client message `id`.
    fn stored_submission(&self, id: &str) -> Result<Option<(usize, Value)>> {
        if self.base == 0 || id.is_empty() {
            return Ok(None);
        }
        self.store()?
            .find(&FIND_SUBMITTED, params![id, self.base as i64])
    }
}

/// Full-history hydration/replacement is one transaction. Keep the connection
/// with its owner so subsequent token commits touch only one projected row.
pub(super) fn persist(timeline: &mut Timeline, path: &Path, agent_id: &str) -> Result<()> {
    // Replacing rows from a partial resident tail would drop stored history.
    ensure!(timeline.base == 0, "Timeline rows are not all resident");
    if let Some(store) = &timeline.storage {
        store.check_target(path, agent_id)?;
    }
    if timeline.storage.is_none() {
        if !path.try_exists()? {
            let (store, sizes) = create(path, agent_id, timeline)?;
            timeline.storage = Some(store);
            timeline.sizes = sizes;
            timeline.storage_dirty = false;
            timeline.trim();
            return Ok(());
        }
        timeline.storage = Some(Store::open(path, agent_id)?);
    }
    let mut store = timeline.storage.take().unwrap();
    timeline.storage_dirty = true;
    let result = store.replace(timeline);
    timeline.storage = Some(store);
    timeline.sizes = result?;
    timeline.storage_dirty = false;
    timeline.trim();
    Ok(())
}

/// Certificate metadata updates never rewrite history. Row mutations clear the
/// certificate in their own transaction.
pub(super) fn certify(timeline: &mut Timeline, revision: Option<Value>) -> Result<()> {
    if timeline.native_revision == revision {
        return Ok(());
    }
    let Some(store) = timeline.storage.as_mut() else {
        return Ok(());
    };
    let transaction = store.connection.transaction()?;
    write_revision(&transaction, revision.as_ref())?;
    transaction.commit()?;
    timeline.native_revision = revision;
    Ok(())
}

fn ensure_storage(timeline: &mut Timeline, path: &Path, agent_id: &str) -> Result<()> {
    if let Some(store) = &timeline.storage {
        store.check_target(path, agent_id)?;
    }
    if timeline.storage.is_none() || timeline.storage_dirty {
        persist(timeline, path, agent_id)?;
    }
    Ok(())
}

/// Commits one projected row with the sequence metadata. Serialization is
/// bounded by the affected projected row, not history size.
fn commit_row(timeline: &mut Timeline, position: usize, encoded: &str) -> Result<()> {
    let store = timeline.store()?;
    if store.temporary.is_some() {
        store
            .connection
            .prepare_cached(UPSERT_ROW)?
            .execute(params![position as i64, encoded])?;
        timeline.native_revision = None;
        return Ok(());
    }
    let transaction = store.connection.unchecked_transaction()?;
    transaction
        .prepare_cached(UPSERT_ROW)?
        .execute(params![position as i64, encoded])?;
    write_header(&transaction, timeline, store.text_tail)?;
    transaction.commit()?;
    timeline.native_revision = None;
    Ok(())
}

pub(super) fn append(
    timeline: &mut Timeline,
    path: &Path,
    agent_id: &str,
    item: Value,
    options: &Value,
) -> Result<Value> {
    ensure_storage(timeline, path, agent_id)?;
    let row = timeline.source_row(item, options);
    commit_flush(timeline, 1, |timeline, transaction, undo| {
        project_row(timeline, row.clone(), Some((transaction, undo)))?;
        Ok(row)
    })
}

/// A text merge only appends bytes and modifies the row's closing metadata.
/// Keep that delta, not a second copy of the growing reply.
struct TextUndo {
    text_len: Option<usize>,
    timestamp: Value,
    seq: Value,
    seq_end: Value,
    ranges_len: usize,
    last_range_end: Option<Value>,
    collapsed_len: usize,
}

impl TextUndo {
    fn capture(row: &Value) -> Self {
        let ranges = row["sourceSeqRanges"].as_array().expect("canonical ranges");
        Self {
            text_len: row["item"]["text"].as_str().map(str::len),
            timestamp: row["timestamp"].clone(),
            seq: row["seq"].clone(),
            seq_end: row["seqEnd"].clone(),
            ranges_len: ranges.len(),
            last_range_end: ranges.last().and_then(|last| last.get("endSeq")).cloned(),
            collapsed_len: row["collapsed"]
                .as_array()
                .expect("canonical collapse")
                .len(),
        }
    }

    fn restore(self, row: &mut Value) {
        if let Some(len) = self.text_len
            && let Some(Value::String(text)) = row["item"].get_mut("text")
        {
            text.truncate(len);
        }
        // A completed request closes its run, so the pre-merge row never had one.
        row["item"]
            .as_object_mut()
            .expect("text item")
            .remove("ompRequest");
        row["timestamp"] = self.timestamp;
        row["seq"] = self.seq;
        row["seqEnd"] = self.seq_end;
        let ranges = row["sourceSeqRanges"]
            .as_array_mut()
            .expect("canonical ranges");
        ranges.truncate(self.ranges_len);
        if let Some(last) = ranges.last_mut() {
            if let Some(end) = self.last_range_end {
                last["endSeq"] = end;
            } else if let Some(last) = last.as_object_mut() {
                last.remove("endSeq");
            }
        }
        row["collapsed"]
            .as_array_mut()
            .expect("canonical collapse")
            .truncate(self.collapsed_len);
    }
}

enum ChangedRow {
    Identity(usize, Value),
    Text(usize, Box<TextUndo>),
}

/// Only changed resident state is retained for rollback, not the whole tail.
struct RowUndo {
    len: usize,
    index: usize,
    row: Option<ChangedRow>,
    identity: Option<(String, Option<usize>)>,
    submitted: Option<(String, Option<usize>)>,
    next_seq: i64,
    min_seq: i64,
}

impl RowUndo {
    fn restore(self, timeline: &mut Timeline) {
        timeline.rows.truncate(self.len);
        match self.row {
            Some(ChangedRow::Identity(index, row)) => timeline.rows[index] = row,
            Some(ChangedRow::Text(index, undo)) => undo.restore(&mut timeline.rows[index]),
            None => {}
        }
        timeline.next_seq = self.next_seq;
        timeline.min_seq = self.min_seq;
        for (map, entry) in [
            (&mut timeline.identities, self.identity),
            (&mut timeline.submitted, self.submitted),
        ] {
            if let Some((id, position)) = entry {
                if let Some(position) = position {
                    map.insert(id, position);
                } else {
                    map.remove(&id);
                }
            }
        }
    }
}

/// A flush is one FULL transaction, including its final sequence metadata.
pub(super) fn append_batch(
    timeline: &mut Timeline,
    path: &Path,
    agent_id: &str,
    entries: Vec<(Value, Value)>,
) -> Result<Vec<Value>> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    ensure_storage(timeline, path, agent_id)?;
    commit_flush(timeline, entries.len(), |timeline, transaction, undo| {
        let mut rows = Vec::with_capacity(entries.len());
        for (item, options) in entries {
            let row = timeline.source_row(item, &options);
            project_row(timeline, row.clone(), Some((transaction, undo)))?;
            rows.push(row);
        }
        Ok(rows)
    })
}

fn commit_flush<T>(
    timeline: &mut Timeline,
    count: usize,
    project: impl FnOnce(&mut Timeline, &Connection, &mut Vec<RowUndo>) -> Result<T>,
) -> Result<T> {
    let mut store = timeline
        .storage
        .take()
        .context("Timeline storage missing")?;
    let old_next = timeline.next_seq;
    let old_min = timeline.min_seq;
    let old_evicted = timeline.evicted_seq_end;
    let old_revision = timeline.native_revision.take();
    let track_sizes = timeline.sizes.len() == timeline.rows.len();
    let mut undo = Vec::with_capacity(count);
    let mut changed = Vec::new();
    let result = (|| {
        let transaction = store.connection.transaction()?;
        let rows = project(timeline, &transaction, &mut undo)?;
        let extension = TextTail::append(&transaction, timeline, &undo, old_next)?;
        if extension.is_none() {
            // A boundary seals the old run *before* trim can evict it. A mixed
            // flush may already have extended that row, so write its final form once.
            changed.reserve(undo.len() + usize::from(store.text_tail.is_some()));
            changed.extend(undo.iter().map(|change| (change.index, 0)));
            if let Some(tail) = store.text_tail {
                changed.push((tail.position - timeline.base, 0));
                transaction.execute("DELETE FROM timeline_text_tail", [])?;
            }
            changed.sort_unstable();
            changed.dedup();
            let mut statement = transaction.prepare_cached(UPSERT_ROW)?;
            for (index, size) in &mut changed {
                *size = store_row(
                    &transaction,
                    &mut statement,
                    timeline,
                    timeline.base + *index,
                    &timeline.rows[*index],
                )?;
            }
        }
        let tail = extension.map(|(tail, _)| tail);
        write_header(&transaction, timeline, tail)?;
        transaction.commit()?;
        store.text_tail = tail;
        Ok((rows, extension))
    })();
    timeline.storage = Some(store);
    match result {
        Ok((rows, extension)) => {
            if let Some((tail, size)) = extension {
                timeline.sizes[tail.position - timeline.base] = size;
            } else if track_sizes {
                for (index, size) in changed {
                    if index == timeline.sizes.len() {
                        timeline.sizes.push(size);
                    } else {
                        timeline.sizes[index] = size;
                    }
                }
            }
            timeline.trim();
            Ok(rows)
        }
        Err(error) => {
            for change in undo.into_iter().rev() {
                change.restore(timeline);
            }
            timeline.next_seq = old_next;
            timeline.min_seq = old_min;
            timeline.evicted_seq_end = old_evicted;
            timeline.native_revision = old_revision;
            Err(error)
        }
    }
}

// Only live publishers need to retain a separate source row. Staged history
// transfers its payload directly into the projection.
fn project_row(
    timeline: &mut Timeline,
    row: Value,
    batch: Option<(&Connection, &mut Vec<RowUndo>)>,
) -> Result<()> {
    let mut row = super::canonical(row);
    let id = super::identity(&row);
    // A lifecycle update of a tool or plugin row older than the resident tail
    // merges into its stored row in place; the tail is unchanged.
    let stored = match &id {
        Some(id) if timeline.base > 0 && !timeline.identities.contains_key(id) => {
            let connection = match &batch {
                Some((connection, _)) => *connection,
                None => &timeline.store()?.connection,
            };
            let item = &row["item"];
            let (key, scope) = if item["type"] == "tool_call" {
                (
                    Cow::Borrowed(item["callId"].as_str().unwrap()),
                    &row["turnId"],
                )
            } else {
                let plugin = item["pluginId"].as_str().unwrap();
                let id = item["id"].as_str().unwrap();
                (Cow::Owned(format!("{plugin}/{id}")), &item["pluginId"])
            };
            let mut found = find_row(
                connection,
                &FIND_IDENTITY,
                params![key, timeline.base as i64, super::kind(item), scope.as_str()],
            )?;
            if let Some((_, stored)) = &mut found {
                restore_tool(connection, stored)?;
            }
            found
        }
        _ => None,
    };
    if let Some((position, mut stored)) = stored
        && super::merge_identity(&mut stored, &mut row)
    {
        timeline.next_seq += 1;
        let committed = write_projected_row(
            timeline,
            position,
            &stored,
            batch.as_ref().map(|(connection, _)| *connection),
        );
        if let Err(error) = committed {
            timeline.next_seq -= 1;
            return Err(error);
        }
        timeline.evicted_seq_end = timeline.evicted_seq_end.max(super::num(&stored, "seqEnd"));
        return Ok(());
    }
    let old_next = timeline.next_seq;
    let old_min = timeline.min_seq;
    let old_len = timeline.rows.len();
    let mut old_row = None;
    let old_identity = id
        .as_ref()
        .and_then(|id| timeline.identities.get(id).copied());
    if let Some(position) = old_identity {
        let index = position - timeline.base;
        old_row = Some(ChangedRow::Identity(index, timeline.rows[index].clone()));
    }
    let submitted_id = (row["item"]["type"] == "user_message")
        .then(|| row["item"]["clientMessageId"].as_str().map(str::to_owned))
        .flatten();
    let old_submitted = submitted_id
        .as_ref()
        .and_then(|id| timeline.submitted.get(id).copied());
    timeline.next_seq += 1;
    let position = timeline.append_canonical(row, |index, previous| {
        old_row = Some(ChangedRow::Text(
            index,
            Box::new(TextUndo::capture(previous)),
        ));
    });
    let index = position - timeline.base;
    let undo = RowUndo {
        len: old_len,
        index,
        row: old_row,
        identity: id.map(|id| (id, old_identity)),
        submitted: submitted_id.map(|id| (id, old_submitted)),
        next_seq: old_next,
        min_seq: old_min,
    };
    if let Some((_, changes)) = batch {
        changes.push(undo);
        return Ok(());
    }
    let committed = serde_json::to_string(&timeline.rows[index])
        .map_err(anyhow::Error::from)
        .and_then(|encoded| {
            commit_row(timeline, position, &encoded).map(|()| encoded.len() as u64)
        });
    let size = match committed {
        Ok(size) => size,
        Err(error) => {
            undo.restore(timeline);
            return Err(error);
        }
    };
    if timeline.sizes.len() == old_len {
        if index == old_len {
            timeline.sizes.push(size);
        } else {
            timeline.sizes[index] = size;
        }
    }
    timeline.trim();
    Ok(())
}

fn write_projected_row(
    timeline: &mut Timeline,
    position: usize,
    row: &Value,
    batch: Option<&Connection>,
) -> Result<()> {
    if let Some(connection) = batch {
        let mut statement = connection.prepare_cached(UPSERT_ROW)?;
        store_row(connection, &mut statement, timeline, position, row)?;
        timeline.native_revision = None;
        Ok(())
    } else {
        commit_row(timeline, position, &serde_json::to_string(row)?)
    }
}

pub(super) fn enrich(
    timeline: &mut Timeline,
    path: &Path,
    agent_id: &str,
    message_id: &str,
    provider_id: &str,
) -> Result<Option<Value>> {
    if timeline.base > 0 {
        timeline.store()?.check_target(path, agent_id)?;
    }
    if let Some((position, mut row)) = timeline.stored_submission(message_id)? {
        row["providerMessageId"] = Value::String(provider_id.to_owned());
        commit_row(timeline, position, &serde_json::to_string(&row)?)?;
        return Ok(Some(row));
    }
    let Some(&position) = timeline.submitted.get(message_id) else {
        return Ok(None);
    };
    ensure_storage(timeline, path, agent_id)?;
    let index = position - timeline.base;
    let previous = timeline.rows[index].get("providerMessageId").cloned();
    timeline.rows[index]["providerMessageId"] = Value::String(provider_id.to_owned());
    let committed = serde_json::to_string(&timeline.rows[index])
        .map_err(anyhow::Error::from)
        .and_then(|encoded| {
            commit_row(timeline, position, &encoded).map(|()| encoded.len() as u64)
        });
    match committed {
        Ok(size) => {
            if timeline.sizes.len() == timeline.rows.len() {
                timeline.sizes[index] = size;
            }
        }
        Err(error) => {
            if let Some(previous) = previous {
                timeline.rows[index]["providerMessageId"] = previous;
            } else {
                timeline.rows[index]
                    .as_object_mut()
                    .unwrap()
                    .remove("providerMessageId");
            }
            return Err(error);
        }
    }
    Ok(Some(timeline.rows[index].clone()))
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use crate::agent::timeline::StreamCoalescer;
    use std::ffi::{c_int, c_void};

    #[derive(Default)]
    struct CommitState {
        attempts: usize,
        reject: bool,
    }

    // The safe rusqlite hooks API is an optional feature. Keep this test-only
    // hook alive until it is unregistered, before its owning timeline is dropped.
    struct CommitHook {
        database: *mut rusqlite::ffi::sqlite3,
        state: Box<CommitState>,
    }

    impl CommitHook {
        fn install(timeline: &mut Timeline, reject: bool) -> Self {
            unsafe extern "C" fn commit(state: *mut c_void) -> c_int {
                let state = unsafe { &mut *state.cast::<CommitState>() };
                state.attempts += 1;
                i32::from(state.reject)
            }
            let mut state = Box::new(CommitState {
                attempts: 0,
                reject,
            });
            let database = unsafe { timeline.storage.as_mut().unwrap().connection.handle() };
            unsafe {
                rusqlite::ffi::sqlite3_commit_hook(
                    database,
                    Some(commit),
                    (&mut *state as *mut CommitState).cast(),
                );
            }
            Self { database, state }
        }
    }

    impl Drop for CommitHook {
        fn drop(&mut self) {
            unsafe {
                rusqlite::ffi::sqlite3_commit_hook(self.database, None, std::ptr::null_mut());
            }
        }
    }

    fn memory(timeline: &Timeline) -> Value {
        json!({
            "epoch": timeline.epoch,
            "rows": timeline.rows,
            "sizes": timeline.sizes,
            "base": timeline.base,
            "evicted": timeline.evicted_seq_end,
            "identities": timeline.identities,
            "submitted": timeline.submitted,
            "next": timeline.next_seq,
            "min": timeline.min_seq,
            "revision": timeline.native_revision,
            "dirty": timeline.storage_dirty,
        })
    }

    #[test]
    fn coalescer_flush_commits_all_rows_once() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.sqlite3");
        let mut timeline = Timeline::load(&path, "agent").unwrap();
        timeline.persist(&path, "agent").unwrap();
        let mut coalescer = StreamCoalescer::new(60);
        let event = |item| json!({"type":"timeline","provider":"omp","turnId":"turn","item":item});
        coalescer.handle(
            "agent",
            &event(json!({"type":"assistant_message","text":"initial"})),
            0,
        );
        for item in [
            json!({"type":"assistant_message","text":"reply"}),
            json!({"type":"reasoning","text":"thought"}),
            json!({"type":"tool_call","callId":"tool","status":"running"}),
        ] {
            assert!(
                coalescer
                    .handle("agent", &event(item), 1)
                    .unwrap()
                    .is_empty()
            );
        }
        let entries: Vec<_> = coalescer
            .flush_due(61)
            .into_iter()
            .map(|event| (event["item"].clone(), event))
            .collect();
        assert_eq!(entries.len(), 3);
        let hook = CommitHook::install(&mut timeline, false);
        let rows = timeline
            .append_batch_persisted(&path, "agent", entries)
            .unwrap();
        assert_eq!(hook.state.attempts, 1);
        assert_eq!(
            rows.iter()
                .map(|row| row["seq"].as_i64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(timeline.next_seq(), 4);
        let synchronous: i64 = timeline
            .storage
            .as_ref()
            .unwrap()
            .connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap();
        assert_eq!(synchronous, 2);
        assert_eq!(
            Timeline::load(&path, "agent").unwrap().all_rows().unwrap(),
            timeline.all_rows().unwrap()
        );
    }

    #[test]
    fn rejected_text_append_and_seal_leave_the_same_recoverable_tail() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeline.sqlite3");
        let mut timeline = Timeline::load(&path, "agent")?;
        let thought = |text: &str| json!({"type":"reasoning","text":text});
        let options = json!({"timestamp":"time"});
        for text in ["first", " second"] {
            timeline.append_persisted(&path, "agent", thought(text), &options)?;
        }
        let before = memory(&timeline);
        let mut hook = CommitHook::install(&mut timeline, true);
        for entries in [
            vec![thought(" not published")],
            vec![
                thought(" not sealed"),
                json!({"type":"user_message","text":"next"}),
            ],
        ] {
            let entries = entries
                .into_iter()
                .map(|item| (item, options.clone()))
                .collect();
            assert!(
                timeline
                    .append_batch_persisted(&path, "agent", entries)
                    .is_err()
            );
            assert_eq!(memory(&timeline), before);
            let saved = Timeline::open_saved(&path, "agent")?;
            assert_eq!(saved.all_rows()?, timeline.rows);
            assert_eq!(saved.next_seq(), timeline.next_seq());
        }
        assert_eq!(hook.state.attempts, 2);
        hook.state.reject = false;
        timeline.append_persisted(&path, "agent", thought(" third"), &options)?;
        let expected = timeline.all_rows()?;
        assert_eq!(expected[0]["item"]["text"], "first second third");
        let entries = (0..RESIDENT_ROWS)
            .map(|i| {
                (
                    json!({"type":"user_message","text":i.to_string()}),
                    options.clone(),
                )
            })
            .collect();
        timeline.append_batch_persisted(&path, "agent", entries)?;
        assert_eq!(timeline.base, 1);
        assert_eq!(timeline.history_row(0)?.as_ref(), &expected[0]);
        let reopened = Timeline::load(&path, "agent")?;
        assert_eq!(reopened.all_rows()?, timeline.all_rows()?);
        Ok(())
    }

    #[test]
    fn rejected_batch_commit_restores_every_row_and_projection_field() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("timeline.sqlite3");
        let mut seed = Timeline::new();
        let options = json!({"timestamp":"2026-01-01T00:00:00.000Z"});
        seed.append(
            json!({"type":"tool_call","callId":"old","status":"running"}),
            &options,
        );
        for index in 0..300 {
            seed.append(json!({"type":"user_message","text":"hello","clientMessageId":format!("client-{index}")}), &options);
        }
        seed.append(
            json!({"type":"assistant_message","text":"before"}),
            &options,
        );
        seed.persist(&path, "agent").unwrap();
        let mut timeline = Timeline::load(&path, "agent").unwrap();
        assert!(timeline.base > 0);
        timeline
            .store()
            .unwrap()
            .connection
            .execute_batch(
                "CREATE TABLE text_writes(position INTEGER);
                 CREATE TRIGGER record_text_write AFTER UPDATE ON timeline_rows
                 WHEN json_extract(new.row_json, '$.item.type') = 'assistant_message'
                 BEGIN INSERT INTO text_writes VALUES (new.position); END;",
            )
            .unwrap();
        certify(&mut timeline, Some(json!({"revision":"before"}))).unwrap();
        let before = memory(&timeline);
        let before_rows = timeline.all_rows().unwrap();
        let mut hook = CommitHook::install(&mut timeline, true);
        let entries = [
            json!({"type":"assistant_message","text":" changed"}),
            json!({"type":"assistant_message","text":" 계속","ompRequest":{"totalTokens":77}}),
            json!({"type":"tool_call","callId":"old","status":"completed"}),
            json!({"type":"tool_call","callId":"new","status":"running"}),
            json!({"type":"tool_call","callId":"new","status":"completed"}),
            json!({"type":"user_message","text":"new","clientMessageId":"new-client"}),
        ]
        .into_iter()
        .map(|item| (item, json!({"timestamp":"2026-01-02T00:00:00.000Z"})))
        .collect();
        assert!(
            timeline
                .append_batch_persisted(&path, "agent", entries)
                .is_err()
        );
        assert_eq!(hook.state.attempts, 1);
        assert_eq!(memory(&timeline), before);
        let saved = Timeline::load(&path, "agent").unwrap();
        assert_eq!(saved.all_rows().unwrap(), before_rows);
        assert_eq!(saved.next_seq, timeline.next_seq);
        assert_eq!(saved.native_revision, timeline.native_revision);
        // The connection and projection remain usable after the rejected COMMIT.
        hook.state.reject = false;
        let source_rows = timeline
            .append_batch_persisted(
                &path,
                "agent",
                vec![
                    (
                        json!({"type":"assistant_message","text":" committed"}),
                        options.clone(),
                    ),
                    (
                        json!({"type":"assistant_message","text":" together"}),
                        options.clone(),
                    ),
                    (
                        json!({"type":"tool_call","callId":"old","status":"completed"}),
                        options,
                    ),
                ],
            )
            .unwrap();
        assert_eq!(hook.state.attempts, 2);
        assert_eq!(source_rows.len(), 3);
        assert_eq!(
            timeline.last_assistant_message().unwrap().as_deref(),
            Some("before committed together")
        );
        let text_writes: i64 = timeline
            .store()
            .unwrap()
            .connection
            .query_row("SELECT count(*) FROM text_writes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(text_writes, 1);
        assert_eq!(
            Timeline::load(&path, "agent").unwrap().all_rows().unwrap(),
            timeline.all_rows().unwrap()
        );
    }
}
