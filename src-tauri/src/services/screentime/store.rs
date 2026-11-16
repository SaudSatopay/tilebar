//! Per app per hour totals in `screentime.sqlite` (spec §5.6).

use std::path::Path;

use std::collections::HashMap;

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Timelike};
use rusqlite::{params, Connection};
use serde::Serialize;
use ts_rs::TS;

use super::tracker::{split_by_hour, Segment};

/// Apps listed in the payload.
pub const TOP_APPS: usize = 5;

/// Payload of `widget:screen-time`.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq, TS)]
#[ts(export)]
pub struct ScreenTimeToday {
    #[ts(type = "number")]
    pub total_secs: u64,
    /// 24 entries: active seconds per local hour of today.
    pub hourly: Vec<u32>,
    /// Busiest apps first.
    pub top_apps: Vec<AppUsage>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[ts(export)]
pub struct AppUsage {
    pub name: String,
    #[ts(type = "number")]
    pub secs: u64,
}

/// The SQLite file. One connection, owned by whoever owns the `Store` (the service thread).
pub struct Store {
    db: Connection,
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Store> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS usage(
                 app TEXT NOT NULL,
                 hour INTEGER NOT NULL,
                 secs INTEGER NOT NULL,
                 PRIMARY KEY(app, hour)
             ) WITHOUT ROWID;",
        )?;
        Ok(Store { db })
    }

    /// Adds `secs` to `app`'s total for the hour starting at `hour_start`. The service writes
    /// through [`Store::record`]; this is the single-row form.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add(&mut self, app: &str, hour_start: DateTime<Local>, secs: u32) -> anyhow::Result<()> {
        upsert(&self.db, app, hour_start.timestamp(), secs)
    }

    /// Adds finished segments, split at hour boundaries, in one transaction.
    pub fn record(&mut self, segments: &[Segment]) -> anyhow::Result<()> {
        let tx = self.db.transaction()?;
        for seg in segments {
            for (hour, secs) in split_by_hour(seg.start, seg.end) {
                upsert(&tx, &seg.app, hour.timestamp(), secs)?;
            }
        }
        Ok(tx.commit()?)
    }

    /// Everything recorded for the local day containing `now`.
    pub fn today(&self, now: DateTime<Local>) -> anyhow::Result<ScreenTimeToday> {
        let (from, to) = day_bounds(now);
        let mut stmt = self.db.prepare("SELECT app, hour, secs FROM usage WHERE hour >= ?1 AND hour < ?2")?;
        let rows = stmt.query_map(params![from.timestamp(), to.timestamp()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        })?;
        let mut hourly = vec![0u32; 24];
        let mut per_app: HashMap<String, u64> = HashMap::new();
        let mut total = 0u64;
        for row in rows {
            let (app, hour, secs) = row?;
            let secs = u64::try_from(secs).unwrap_or(0);
            total += secs;
            *per_app.entry(app).or_default() += secs;
            if let Some(h) = Local.timestamp_opt(hour, 0).single().map(|t| t.hour() as usize) {
                hourly[h] = hourly[h].saturating_add(u32::try_from(secs).unwrap_or(u32::MAX));
            }
        }
        let mut top_apps: Vec<AppUsage> = per_app.into_iter().map(|(name, secs)| AppUsage { name, secs }).collect();
        top_apps.sort_by(|a, b| b.secs.cmp(&a.secs).then_with(|| a.name.cmp(&b.name)));
        top_apps.truncate(TOP_APPS);
        Ok(ScreenTimeToday { total_secs: total, hourly, top_apps })
    }

    /// Deletes hours that began more than `days` days before `now`; returns the rows removed.
    pub fn purge_older_than(&mut self, days: u32, now: DateTime<Local>) -> anyhow::Result<usize> {
        let cutoff = (now - Duration::days(i64::from(days))).timestamp();
        Ok(self.db.execute("DELETE FROM usage WHERE hour < ?1", params![cutoff])?)
    }
}

fn upsert(db: &Connection, app: &str, hour: i64, secs: u32) -> anyhow::Result<()> {
    db.execute(
        "INSERT INTO usage(app, hour, secs) VALUES(?1, ?2, ?3)
         ON CONFLICT(app, hour) DO UPDATE SET secs = secs + excluded.secs",
        params![app, hour, i64::from(secs)],
    )?;
    Ok(())
}

/// Local midnight at the start of `now`'s day and of the next day.
fn day_bounds(now: DateTime<Local>) -> (DateTime<Local>, DateTime<Local>) {
    let midnight = |d: NaiveDate| {
        let naive = d.and_hms_opt(0, 0, 0).expect("midnight exists");
        // A zone whose DST jump skips midnight: start the day at the first moment that exists.
        Local.from_local_datetime(&naive).earliest().or_else(|| Local.from_local_datetime(&(naive + Duration::hours(1))).earliest())
    };
    let day = now.date_naive();
    let from = midnight(day).unwrap_or(now);
    let to = day.succ_opt().and_then(midnight).unwrap_or(from + Duration::hours(24));
    (from, to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn t(h: u32, m: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 16, h, m, 0).unwrap()
    }

    fn mem() -> Store {
        Store::open(Path::new(":memory:")).unwrap()
    }

    #[test]
    fn store_today_sums_and_ranks() {
        let mut s = mem();
        s.add("A", t(10, 0), 3600).unwrap();
        s.add("B", t(10, 0), 1800).unwrap();
        s.add("A", t(11, 0), 600).unwrap();
        let today = s.today(t(12, 0)).unwrap();
        assert_eq!(today.total_secs, 6000);
        assert_eq!(today.hourly.len(), 24);
        assert_eq!(today.hourly[10], 5400);
        assert_eq!(today.hourly[11], 600);
        assert_eq!(today.top_apps[0], AppUsage { name: "A".into(), secs: 4200 });
        assert_eq!(today.top_apps[1], AppUsage { name: "B".into(), secs: 1800 });
    }

    #[test]
    fn add_accumulates_into_the_same_row() {
        let mut s = mem();
        s.add("A", t(10, 0), 100).unwrap();
        s.add("A", t(10, 0), 50).unwrap();
        assert_eq!(s.today(t(12, 0)).unwrap().total_secs, 150);
    }

    #[test]
    fn today_ignores_other_days() {
        let mut s = mem();
        s.add("A", t(10, 0), 100).unwrap();
        s.add("A", t(10, 0) - Duration::days(1), 999).unwrap();
        s.add("A", t(10, 0) + Duration::days(1), 999).unwrap();
        assert_eq!(s.today(t(12, 0)).unwrap().total_secs, 100);
    }

    #[test]
    fn today_lists_only_the_busiest_apps_but_totals_all() {
        let mut s = mem();
        for i in 0..8u32 {
            s.add(&format!("app{i}"), t(9, 0), 100 + i).unwrap();
        }
        let today = s.today(t(12, 0)).unwrap();
        assert_eq!(today.top_apps.len(), TOP_APPS);
        assert_eq!(today.top_apps[0].name, "app7");
        assert_eq!(today.total_secs, (0..8u64).map(|i| 100 + i).sum::<u64>());
    }

    #[test]
    fn record_splits_segments_across_hours() {
        let mut s = mem();
        s.record(&[Segment { app: "A".into(), start: t(10, 50), end: t(11, 5) }]).unwrap();
        let today = s.today(t(12, 0)).unwrap();
        assert_eq!((today.hourly[10], today.hourly[11]), (600, 300));
    }

    #[test]
    fn empty_database_gives_zeros() {
        let today = mem().today(t(12, 0)).unwrap();
        assert_eq!(today, ScreenTimeToday { total_secs: 0, hourly: vec![0; 24], top_apps: vec![] });
    }

    #[test]
    fn purge_drops_rows_older_than_90_days() {
        let mut s = mem();
        let now = t(12, 0);
        s.add("old", now - Duration::days(91), 100).unwrap();
        s.add("edge", now - Duration::days(89), 100).unwrap();
        s.add("new", now, 100).unwrap();
        assert_eq!(s.purge_older_than(90, now).unwrap(), 1);
        assert_eq!(s.today(now).unwrap().total_secs, 100);
        // The 89-day-old row survived: its day is still readable.
        assert_eq!(s.today(now - Duration::days(89)).unwrap().total_secs, 100);
        assert_eq!(s.today(now - Duration::days(91)).unwrap().total_secs, 0);
    }

    #[test]
    fn data_survives_reopening_the_file() {
        let dir = std::env::temp_dir().join(format!("tilebar-st-{}", std::process::id()));
        let path = dir.join("nested").join("screentime.sqlite");
        {
            let mut s = Store::open(&path).unwrap();
            s.add("A", t(10, 0), 77).unwrap();
        }
        assert_eq!(Store::open(&path).unwrap().today(t(12, 0)).unwrap().total_secs, 77);
        let _ = std::fs::remove_dir_all(dir);
    }
}
