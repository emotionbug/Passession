use super::{ChangedRow, RowUndo, Store, Timeline, encoded_bytes, read_page_metadata};
use crate::agent::timeline::{kind, num, text_collapse};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Row, params};
use serde_json::{Value, json};

// Only the last display row can grow by contiguous text. Store one suffix per
// flush, not a second event log. The next non-continuation seals the whole run.
pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS timeline_text_tail (
    start_seq INTEGER PRIMARY KEY CHECK(start_seq > 0),
    end_seq INTEGER NOT NULL CHECK(end_seq >= start_seq),
    position INTEGER NOT NULL CHECK(position >= 0),
    timestamp TEXT NOT NULL,
    suffix TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS timeline_revision_text AFTER INSERT ON timeline_text_tail
BEGIN DELETE FROM timeline_native_revision; END;";

#[derive(Clone, Copy, Debug)]
pub(super) struct TextTail {
    pub(super) position: usize,
    pub(super) end: i64,
}

impl TextTail {
    pub(super) fn load(connection: &Connection, count: usize, next_seq: i64) -> Result<Self> {
        let (position, end) = connection.query_row(
            "SELECT position, end_seq FROM timeline_text_tail ORDER BY start_seq DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
        )?;
        let tail = Self {
            position: usize::try_from(position)?,
            end,
        };
        ensure!(
            count.checked_sub(1) == Some(tail.position)
                && tail.end.checked_add(1) == Some(next_seq),
            "Invalid timeline text tail"
        );
        Ok(tail)
    }

    pub(super) fn append(
        connection: &Connection,
        timeline: &Timeline,
        undo: &[RowUndo],
        start: i64,
    ) -> Result<Option<(Self, u64)>> {
        // Projection already checked message, turn and provider identities. A
        // gap (including an update to an evicted tool) ends that text run.
        let Some(ChangedRow::Text(index, before)) = undo.first().and_then(|u| u.row.as_ref())
        else {
            return Ok(None);
        };
        let row = &timeline.rows[*index];
        let end = timeline.next_seq - 1;
        if num(row, "seqEnd") != end
            || before.seq_end.as_i64() != Some(start - 1)
            || before.last_range_end.as_ref() != Some(&before.seq_end)
            || row["item"].get("ompRequest").is_some()
        {
            return Ok(None);
        }
        let Some(offset) = before.text_len else {
            return Ok(None);
        };
        let suffix = &row["item"]["text"].as_str().expect("merged text")[offset..];
        let position = timeline.base + *index;
        connection
            .prepare_cached(
                "INSERT INTO timeline_text_tail(start_seq, end_seq, position, timestamp, suffix)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                start,
                end,
                position as i64,
                row["timestamp"].as_str(),
                suffix
            ])?;

        // Charge the same compact JSON size as a sealed row. Count only the
        // new escaped bytes and changed fields, including decimal rollovers.
        let old_metadata = encoded_bytes(&before.timestamp)
            + encoded_bytes(&before.seq)
            + 2 * encoded_bytes(&before.seq_end);
        let new_metadata = encoded_bytes(&row["timestamp"]) + 3 * encoded_bytes(&end);
        let mut size =
            timeline.sizes[*index] - old_metadata + new_metadata + encoded_bytes(suffix) - 2;
        if let Some(collapse) = row["collapsed"].get(before.collapsed_len) {
            size += encoded_bytes(collapse) + u64::from(before.collapsed_len != 0);
        }
        Ok(Some((Self { position, end }, size)))
    }

    pub(super) fn restore(self, connection: &Connection, row: &mut Value) -> Result<()> {
        let ty = kind(&row["item"]);
        ensure!(
            matches!(ty, "assistant_message" | "reasoning")
                && row["item"].get("ompRequest").is_none(),
            "Invalid timeline text base"
        );
        let collapse = text_collapse(ty);
        let base = num(row, "seqEnd");
        let mut end = base;
        let mut statement = connection.prepare_cached(
            "SELECT start_seq, end_seq, position, timestamp, suffix FROM timeline_text_tail ORDER BY start_seq",
        )?;
        let mut chunks = statement.query([])?;
        let Some(Value::String(text)) = row["item"].get_mut("text") else {
            anyhow::bail!("Missing timeline text base");
        };
        let mut timestamp = None;
        while let Some(chunk) = chunks.next()? {
            let start = chunk.get::<_, i64>(0)?;
            ensure!(
                chunk.get::<_, i64>(2)? == self.position as i64
                    && end.checked_add(1) == Some(start),
                "Discontinuous timeline text tail"
            );
            end = chunk.get(1)?;
            ensure!(
                end >= start && end <= self.end,
                "Invalid timeline text range"
            );
            text.push_str(chunk.get_ref(4)?.as_str()?);
            if end == self.end {
                timestamp = Some(chunk.get::<_, String>(3)?);
            }
        }
        row["timestamp"] = Value::String(timestamp.context("Incomplete timeline text tail")?);
        self.extend_ranges(base, &mut row["sourceSeqRanges"])?;
        row["seqEnd"] = json!(end);
        row["seq"] = json!(end);
        let collapsed = row["collapsed"]
            .as_array_mut()
            .context("Invalid timeline collapse")?;
        if !collapsed.iter().any(|value| value == collapse) {
            collapsed.push(json!(collapse));
        }
        Ok(())
    }

    fn extend_ranges(self, base: i64, ranges: &mut Value) -> Result<()> {
        let last = ranges
            .as_array_mut()
            .and_then(|ranges| ranges.last_mut())
            .context("Missing timeline text range")?;
        ensure!(
            num(last, "endSeq") == base && base < self.end,
            "Invalid timeline text range"
        );
        last["endSeq"] = json!(self.end);
        Ok(())
    }
}

impl Store {
    pub(super) fn sealed_end(&self, end: usize) -> usize {
        self.text_tail.map_or(end, |tail| tail.position.min(end))
    }

    pub(super) fn restore_text(&self, position: usize, row: &mut Value) -> Result<()> {
        if let Some(tail) = self.text_tail.filter(|tail| tail.position == position) {
            tail.restore(&self.connection, row)?;
        }
        Ok(())
    }

    // Selection only needs the closing range. Do not read the text of a
    // possibly very large answer unless its body actually enters the page.
    pub(super) fn page_metadata(&self, row: &Row<'_>) -> Result<(i64, i64, Value)> {
        let (start, mut end, mut ranges) = read_page_metadata(row)?;
        if let Some(tail) = self.text_tail
            && row.get::<_, i64>(0)? == tail.position as i64
        {
            tail.extend_ranges(end, &mut ranges)?;
            end = tail.end;
        }
        Ok((start, end, ranges))
    }
}
