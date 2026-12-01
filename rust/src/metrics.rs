//! Daily operational counters persisted in `metrics_daily`.
//!
//! Counters are incremented inside the caller's transaction, so a metric never
//! claims a write that rolled back. `snapshot` is what the sidecar `stats` op
//! and dashboards read.

use std::collections::BTreeMap;

use rusqlite::{params, Connection};

use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayMetrics {
    pub day: String,
    pub values: BTreeMap<String, i64>,
}

/// Increment one counter for the UTC day containing `now_ms`.
pub fn bump(conn: &Connection, metric: &str, delta: i64, now_ms: i64) -> Result<()> {
    let day = day_of(now_ms);
    conn.execute(
        "INSERT INTO metrics_daily(day, metric, value, updated_at) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT(day, metric) DO UPDATE SET \
           value = metrics_daily.value + excluded.value, \
           updated_at = excluded.updated_at",
        params![day, metric, delta, now_ms],
    )?;
    Ok(())
}

/// Increment several counters atomically.
pub fn bump_many(conn: &Connection, counters: &[(&str, i64)], now_ms: i64) -> Result<()> {
    for (metric, delta) in counters {
        bump(conn, metric, *delta, now_ms)?;
    }
    Ok(())
}

/// Read the last `days` days, newest first.
pub fn snapshot(conn: &Connection, days: usize, now_ms: i64) -> Result<Vec<DayMetrics>> {
    let cutoff = day_of(now_ms - (days as i64) * 86_400_000);
    let mut stmt = conn.prepare(
        "SELECT day, metric, value FROM metrics_daily WHERE day >= ?1 ORDER BY day DESC, metric",
    )?;
    let rows = stmt
        .query_map(params![cutoff], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out: Vec<DayMetrics> = Vec::new();
    for (day, metric, value) in rows {
        match out.last_mut() {
            Some(last) if last.day == day => {
                last.values.insert(metric, value);
            }
            _ => out.push(DayMetrics {
                day,
                values: BTreeMap::from([(metric, value)]),
            }),
        }
    }
    Ok(out)
}

/// `YYYY-MM-DD` in UTC for a millisecond timestamp.
pub fn day_of(now_ms: i64) -> String {
    let days = now_ms.div_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant's days→civil algorithm, avoiding a chrono dependency.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_of_known_epochs() {
        assert_eq!(day_of(0), "1970-01-01");
        assert_eq!(day_of(86_400_000), "1970-01-02");
        // 2026-11-30T00:00:00Z
        assert_eq!(day_of(1_796_006_400_000), "2026-11-30");
    }
}
