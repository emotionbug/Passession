use anyhow::{Result, anyhow, bail, ensure};
use chrono::{DateTime, Datelike, Duration, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Cadence {
    #[serde(rename = "every")]
    Every {
        #[serde(rename = "everyMs")]
        every_ms: i64,
    },
    #[serde(rename = "cron")]
    Cron {
        expression: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
    },
}

fn field(source: &str, min: u32, max: u32, name: &str) -> Result<u64> {
    let mut bits = 0u64;
    for part in source.split(',') {
        ensure!(!part.is_empty(), "Invalid cron {name} field");
        let mut step_parts = part.split('/');
        let base = step_parts.next().unwrap();
        let step = if let Some(s) = step_parts.next() {
            let n: f64 = s.parse().map_err(|_| anyhow!("Invalid cron {name} step"))?;
            ensure!(
                n.is_finite()
                    && n > 0.0
                    && n.fract() == 0.0
                    && s.bytes().all(|b| b.is_ascii_digit())
                    && ryu_js::Buffer::new().format_finite(n) == s
                    && step_parts.next().is_none(),
                "Invalid cron {name} step"
            );
            // Larger valid JS integers still select only the range's first value.
            n.min(u32::MAX as f64) as u32
        } else {
            1
        };
        let number = |s: &str| -> Result<u32> {
            ensure!(
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
                "Invalid cron {name} value"
            );
            s.parse().map_err(|_| anyhow!("Invalid cron {name} value"))
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((a, b)) = base.split_once('-') {
            let (a, b) = (number(a)?, number(b)?);
            ensure!(a <= b && a >= min && b <= max, "Invalid cron {name} range");
            (a, b)
        } else {
            let n = number(base)?;
            ensure!(n >= min && n <= max, "Invalid cron {name} value");
            (n, n)
        };
        for n in (start..=end).step_by(step as usize) {
            bits |= 1u64 << n;
        }
    }
    Ok(bits)
}

fn parse(expression: &str) -> Result<[u64; 5]> {
    let mut parts = expression.split_whitespace();
    let [
        Some(min),
        Some(hour),
        Some(day),
        Some(month),
        Some(weekday),
        None,
    ] = std::array::from_fn(|_| parts.next())
    else {
        bail!("Cron expressions must have 5 fields");
    };
    Ok([
        field(min, 0, 59, "minute")?,
        field(hour, 0, 23, "hour")?,
        field(day, 1, 31, "day-of-month")?,
        field(month, 1, 12, "month")?,
        field(weekday, 0, 6, "day-of-week")?,
    ])
}

fn zone(name: Option<&str>) -> Result<Tz> {
    let Some(name) = name else {
        return Ok(chrono_tz::UTC);
    };
    if let Ok(tz) = name.parse::<Tz>() {
        return Ok(tz);
    }
    // Intl accepts IANA identifiers case-insensitively, including aliases.
    chrono_tz::TZ_VARIANTS
        .iter()
        .find(|tz| tz.name().eq_ignore_ascii_case(name))
        .copied()
        .ok_or_else(|| anyhow!("Invalid cron time zone: {name}"))
}

const DAY: u32 = 24 * 60;
const HORIZON: u32 = 366 * DAY;

fn add_minutes(at: DateTime<Utc>, minutes: u32) -> Result<DateTime<Utc>> {
    at.checked_add_signed(Duration::minutes(i64::from(minutes)))
        .ok_or_else(|| anyhow!("Schedule timestamp overflow"))
}

struct Cron<'a> {
    expression: &'a str,
    fields: [u64; 5],
    tz: Tz,
}

impl<'a> Cron<'a> {
    fn new(expression: &'a str, timezone: Option<&str>) -> Result<Self> {
        Ok(Self {
            expression,
            fields: parse(expression)?,
            tz: zone(timezone)?,
        })
    }

    fn matches_date(&self, date: &impl Datelike) -> bool {
        self.fields[3] & (1 << date.month()) != 0
            && self.fields[2] & (1 << date.day()) != 0
            && self.fields[4] & (1 << date.weekday().num_days_from_sunday()) != 0
    }

    fn utc_slot(&self, start: u32) -> Option<u32> {
        let mut hours = self.fields[1] & (u64::MAX << (start / 60));
        while hours != 0 {
            let hour = hours.trailing_zeros();
            let minutes = if hour == start / 60 {
                self.fields[0] & (u64::MAX << (start % 60))
            } else {
                self.fields[0]
            };
            if minutes != 0 {
                return Some(hour * 60 + minutes.trailing_zeros());
            }
            hours &= hours - 1;
        }
        None
    }

    // The grid is UTC minutes, even for historical offsets containing seconds.
    fn first_within(&self, after: DateTime<Utc>, mut left: u32) -> Result<Option<DateTime<Utc>>> {
        let timestamp = (after.timestamp().div_euclid(60) + 1) * 60;
        let mut cursor = Utc
            .timestamp_opt(timestamp, 0)
            .single()
            .ok_or_else(|| anyhow!("Schedule timestamp overflow"))?;
        while left > 0 {
            let date = cursor.date_naive();
            let start = cursor.hour() * 60 + cursor.minute();
            let span = left.min(DAY - start);
            left -= span;
            if self.tz == chrono_tz::UTC {
                if self.matches_date(&date)
                    && let Some(slot) = self.utc_slot(start)
                    && slot - start < span
                {
                    return Ok(Some(add_minutes(cursor, slot - start)?));
                }
            } else if self.matches_date(&date)
                || date.pred_opt().is_some_and(|d| self.matches_date(&d))
                || date.succ_opt().is_some_and(|d| self.matches_date(&d))
            {
                // Every IANA offset is less than a day in magnitude. Only these
                // three dates can intersect this UTC day, including a date-line
                // change. On candidate days, visit real instants in UTC order
                // instead of inventing or collapsing a local time in a DST fold.
                for _ in 0..span {
                    let local = cursor.with_timezone(&self.tz);
                    if self.fields[0] & (1 << local.minute()) != 0
                        && self.fields[1] & (1 << local.hour()) != 0
                        && self.matches_date(&local)
                    {
                        return Ok(Some(cursor));
                    }
                    cursor = add_minutes(cursor, 1)?;
                }
                continue;
            }
            cursor = add_minutes(cursor, span)?;
        }
        Ok(None)
    }

    fn next(&self, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
        self.first_within(after, HORIZON)?.ok_or_else(|| {
            anyhow!(
                "Unable to compute next run time for cron expression: {}",
                self.expression
            )
        })
    }

    fn advance_past(&self, mut cursor: DateTime<Utc>, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
        let now_minute = now.timestamp().div_euclid(60);
        while cursor <= now {
            let elapsed = now_minute - cursor.timestamp().div_euclid(60);
            if elapsed == 0 {
                return self.next(cursor);
            }
            // A match after now is reachable without replay if it is already
            // within this cursor's horizon. Never leap over an unreachable gap.
            if elapsed < i64::from(HORIZON)
                && let Some(next) = self.first_within(now, HORIZON - elapsed as u32)?
            {
                return Ok(next);
            }
            let span = elapsed.min(i64::from(HORIZON)) as u32;
            let half = span / 2;
            if half > 0
                && let Some(anchor) = self.first_within(add_minutes(cursor, half)?, span - half)?
            {
                cursor = anchor;
            } else {
                cursor = self.next(cursor)?;
            }
        }
        Ok(cursor)
    }
}

impl Cadence {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Every { every_ms } => {
                ensure!(*every_ms > 0, "everyMs must be a positive integer")
            }
            Self::Cron {
                expression,
                timezone,
            } => {
                Cron::new(expression, timezone.as_deref())?;
            }
        }
        Ok(())
    }
    pub fn next(&self, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
        match self {
            Self::Every { every_ms } => {
                ensure!(*every_ms > 0, "everyMs must be a positive integer");
                after
                    .checked_add_signed(Duration::milliseconds(*every_ms))
                    .ok_or_else(|| anyhow!("Schedule timestamp overflow"))
            }
            Self::Cron {
                expression,
                timezone,
            } => Cron::new(expression, timezone.as_deref())?.next(after),
        }
    }
    pub fn advance_past(&self, cursor: DateTime<Utc>, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
        if cursor > now {
            return Ok(cursor);
        }
        match self {
            Self::Every { every_ms } => {
                ensure!(*every_ms > 0, "everyMs must be a positive integer");
                let slots = now
                    .signed_duration_since(cursor)
                    .num_milliseconds()
                    .div_euclid(*every_ms)
                    + 1;
                let delta = slots
                    .checked_mul(*every_ms)
                    .ok_or_else(|| anyhow!("Schedule timestamp overflow"))?;
                cursor
                    .checked_add_signed(Duration::milliseconds(delta))
                    .ok_or_else(|| anyhow!("Schedule timestamp overflow"))
            }
            Self::Cron {
                expression,
                timezone,
            } => Cron::new(expression, timezone.as_deref())?.advance_past(cursor, now),
        }
    }
    pub fn inherit_timezone(&mut self, current: &Self) {
        if let (Self::Cron { timezone: next, .. }, Self::Cron { timezone: old, .. }) =
            (self, current)
            && next.is_none()
        {
            *next = old.clone();
        }
    }
    pub fn run_on_create(&self) -> bool {
        matches!(self, Self::Every { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    #[test]
    fn cron_uses_and_and_strict_next_minute() {
        let c = Cadence::Cron {
            expression: "0 9 1 * 1".into(),
            timezone: None,
        };
        assert_eq!(
            c.next(at("2026-05-01T00:00:00Z")).unwrap(),
            at("2026-06-01T09:00:00Z")
        );
        let c = Cadence::Cron {
            expression: "* * * * *".into(),
            timezone: None,
        };
        assert_eq!(
            c.next(at("2026-01-01T00:00:00Z")).unwrap(),
            at("2026-01-01T00:01:00Z")
        );
    }
    #[test]
    fn dst_gap_is_skipped_and_fold_has_two_instants() {
        let c = Cadence::Cron {
            expression: "30 2 * * *".into(),
            timezone: Some("America/New_York".into()),
        };
        assert_eq!(
            c.next(at("2026-03-08T06:59:00Z")).unwrap(),
            at("2026-03-09T06:30:00Z")
        );
        let c = Cadence::Cron {
            expression: "30 1 * * *".into(),
            timezone: Some("America/New_York".into()),
        };
        assert_eq!(
            c.next(at("2026-11-01T05:30:00Z")).unwrap(),
            at("2026-11-01T06:30:00Z")
        );
    }

    #[test]
    fn sparse_catch_up_preserves_unreachable_gaps_and_inclusive_horizon() {
        let leap = Cadence::Cron {
            expression: "0 0 29 2 *".into(),
            timezone: None,
        };
        let start = at("2023-02-28T00:00:00Z");
        let goal = at("2024-02-29T00:00:00Z");
        assert_eq!(leap.next(start).unwrap(), goal);
        assert!(leap.next(start - Duration::minutes(1)).is_err());
        // Looking only after `now` would resurrect a schedule that failed years earlier.
        assert!(
            leap.advance_past(at("2020-02-29T00:00:00Z"), start)
                .is_err()
        );
        let annual = Cadence::Cron {
            expression: "0 0 1 3 *".into(),
            timezone: None,
        };
        assert_eq!(
            annual
                .advance_past(at("2020-03-01T00:00:00Z"), at("2026-03-01T00:00:00Z"))
                .unwrap(),
            at("2027-03-01T00:00:00Z")
        );
    }

    #[test]
    fn multiple_slots_skip_the_used_minute_and_recover_after_long_downtime() {
        let c = Cadence::Cron {
            expression: "0,17 4,6 * * *".into(),
            timezone: None,
        };
        let now = at("2026-02-04T04:17:40.300Z");
        assert_eq!(c.next(now).unwrap(), at("2026-02-04T06:00:00Z"));
        assert_eq!(
            c.advance_past(at("2019-02-04T04:17:00Z"), now).unwrap(),
            at("2026-02-04T06:00:00Z")
        );
    }

    #[test]
    fn utc_minute_schedule_preserves_historical_and_non_hour_offsets() {
        for (zone, expression, after, expected) in [
            (
                "Asia/Kathmandu",
                "0 0 1 1 *",
                "2025-12-30T00:00:00Z",
                "2025-12-31T18:15:00Z",
            ),
            (
                "Australia/Lord_Howe",
                "45 1 * * *",
                "2026-04-04T14:45:00Z",
                "2026-04-04T15:15:00Z",
            ),
            (
                "Africa/Monrovia",
                "0 0 * * *",
                "1971-02-12T00:44:00Z",
                "1971-02-12T00:45:00Z",
            ),
            (
                "Pacific/Apia",
                "0 0 30 12 *",
                "2011-12-29T12:00:00Z",
                "2012-12-29T10:00:00Z",
            ),
        ] {
            let cadence = Cadence::Cron {
                expression: expression.into(),
                timezone: Some(zone.into()),
            };
            assert_eq!(cadence.next(at(after)).unwrap(), at(expected), "{zone}");
        }
    }

    #[test]
    #[ignore = "scheduler wall-clock timing; excludes executing the scheduled agent"]
    fn perf_automation_cron_deadlines() {
        for (label, expression, zone, start, now, expected) in [
            (
                "48-hour restart",
                "* * * * *",
                Some("America/New_York"),
                "2026-03-06T12:00:00Z",
                "2026-03-08T12:00:00Z",
                "2026-03-08T12:01:00Z",
            ),
            (
                "seasonal UTC",
                "0 9 1 12 *",
                None,
                "2026-05-01T00:00:00Z",
                "2026-05-01T00:00:00Z",
                "2026-12-01T09:00:00Z",
            ),
            (
                "seasonal New York",
                "0 9 1 12 *",
                Some("America/New_York"),
                "2026-05-01T00:00:00Z",
                "2026-05-01T00:00:00Z",
                "2026-12-01T14:00:00Z",
            ),
        ] {
            let cadence = Cadence::Cron {
                expression: expression.into(),
                timezone: zone.map(str::to_owned),
            };
            let (start, now, expected) = (at(start), at(now), at(expected));
            for _ in 0..5 {
                let began = std::time::Instant::now();
                let result = std::hint::black_box(&cadence)
                    .advance_past(start, now)
                    .unwrap();
                let elapsed = began.elapsed();
                assert_eq!(result, expected);
                eprintln!("automation cron {label}: {elapsed:?}");
            }
        }
    }
}
