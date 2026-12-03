use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

pub const DAY: i64 = 86_400;
pub const RETENTION: i64 = 30 * DAY;
pub const MAX_GAP: i64 = 60;
pub const VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Metrics {
    pub pv_w: Option<f64>,
    pub load_w: Option<f64>,
    /// Positive is grid import. Negative is export.
    pub grid_w: Option<f64>,
    /// Positive is battery discharge. Negative is charge.
    pub battery_w: Option<f64>,
    pub soc_pct: Option<f64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub version: u8,
    pub source: String,
    pub timestamp: i64,
    pub metrics: Metrics,
}

impl Sample {
    pub fn validate(&self, now: i64) -> Result<()> {
        ensure!(self.version == VERSION, "unsupported telemetry version");
        ensure!(
            !self.source.is_empty()
                && self.source.len() <= 64
                && self
                    .source
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "invalid source ID"
        );
        ensure!(
            (now - RETENTION..=now + 5).contains(&self.timestamp),
            "sample timestamp outside accepted range"
        );

        let m = self.metrics;
        let powers = [m.pv_w, m.load_w, m.grid_w, m.battery_w];
        ensure!(
            powers
                .into_iter()
                .flatten()
                .all(|n| n.is_finite() && n.abs() <= 10_000_000.0),
            "power reading outside accepted range"
        );
        ensure!(
            m.pv_w.unwrap_or_default() >= 0.0 && m.load_w.unwrap_or_default() >= 0.0,
            "solar and load readings must be non-negative"
        );
        ensure!(
            m.soc_pct.is_none_or(|n| (0.0..=100.0).contains(&n)),
            "battery percentage outside 0–100"
        );
        ensure!(
            powers.iter().any(Option::is_some) || m.soc_pct.is_some(),
            "sample contains no readings"
        );
        Ok(())
    }
}

pub struct Store {
    connection: Connection,
    last_trim: i64,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open database {}", path.display()))?;
        Self::initialise(Connection::open(path)?)
    }

    pub fn memory() -> Result<Self> {
        Self::initialise(Connection::open_in_memory()?)
    }

    fn initialise(connection: Connection) -> Result<Self> {
        connection.busy_timeout(std::time::Duration::from_secs(3))?;
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS source (singleton INTEGER PRIMARY KEY CHECK (singleton=1), id TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS samples (
                ts INTEGER PRIMARY KEY, pv REAL, load REAL, grid REAL, battery REAL, soc REAL
             );",
        )?;
        Ok(Self {
            connection,
            last_trim: 0,
        })
    }

    pub fn put(&mut self, sample: &Sample) -> Result<()> {
        let now = now();
        sample.validate(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO source VALUES (1, ?1) ON CONFLICT DO NOTHING",
            [&sample.source],
        )?;
        let registered: String =
            tx.query_row("SELECT id FROM source WHERE singleton=1", [], |r| r.get(0))?;
        ensure!(
            registered == sample.source,
            "database belongs to a different telemetry source"
        );
        let m = sample.metrics;
        tx.execute(
            "INSERT OR REPLACE INTO samples (ts, pv, load, grid, battery, soc) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![sample.timestamp, m.pv_w, m.load_w, m.grid_w, m.battery_w, m.soc_pct],
        )?;
        let trim = now - self.last_trim >= 3600;
        if trim {
            tx.execute("DELETE FROM samples WHERE ts < ?1", [now - RETENTION])?;
        }
        tx.commit()?;
        if trim {
            self.last_trim = now;
        }
        Ok(())
    }

    pub fn latest(&self) -> Result<Option<Sample>> {
        Ok(self
            .connection
            .query_row(
                "SELECT ts, pv, load, grid, battery, soc, source.id
             FROM samples CROSS JOIN source ORDER BY ts DESC LIMIT 1",
                [],
                |row| {
                    Ok(Sample {
                        version: VERSION,
                        source: row.get(6)?,
                        timestamp: row.get(0)?,
                        metrics: metrics(row)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn history(&self, from: i64, to: i64, bucket: i64) -> Result<Vec<Point>> {
        let mut query = self.connection.prepare(
            "SELECT ts / ?3 * ?3 AS bucket, avg(pv), avg(load), avg(grid), avg(battery), avg(soc), count(*)
             FROM samples WHERE ts >= ?1 AND ts < ?2 GROUP BY bucket ORDER BY bucket",
        )?;
        Ok(query
            .query_map(params![from, to, bucket], |row| {
                Ok(Point {
                    timestamp: row.get(0)?,
                    metrics: metrics(row)?,
                    samples: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn energy(&self, from: i64, to: i64) -> Result<Energy> {
        let mut totals = Energy::default();
        let mut query = self.connection.prepare(
            "SELECT ts, pv, load, grid, battery, soc FROM samples WHERE ts BETWEEN ?1 AND ?2 ORDER BY ts",
        )?;
        let mut rows = query.query(params![from - MAX_GAP, to + MAX_GAP])?;
        let mut previous: Option<(i64, Metrics)> = None;
        while let Some(row) = rows.next()? {
            let timestamp: i64 = row.get(0)?;
            let current = metrics(row)?;
            if let Some((before, old)) = previous {
                let seconds = timestamp.min(to) - before.max(from);
                if seconds > 0 && timestamp - before <= MAX_GAP {
                    totals.add(old, current, seconds);
                }
            }
            previous = Some((timestamp, current));
        }
        Ok(totals)
    }
}

fn metrics(row: &Row<'_>) -> rusqlite::Result<Metrics> {
    Ok(Metrics {
        pv_w: row.get(1)?,
        load_w: row.get(2)?,
        grid_w: row.get(3)?,
        battery_w: row.get(4)?,
        soc_pct: row.get(5)?,
    })
}

#[derive(Serialize)]
pub struct Point {
    pub timestamp: i64,
    #[serde(flatten)]
    pub metrics: Metrics,
    pub samples: i64,
}

#[derive(Default, Serialize)]
pub struct Estimate {
    kwh: Option<f64>,
    covered_seconds: i64,
}

#[derive(Default, Serialize)]
pub struct Energy {
    pv: Estimate,
    load: Estimate,
    grid_import: Estimate,
    grid_export: Estimate,
    battery_charge: Estimate,
    battery_discharge: Estimate,
}

impl Energy {
    fn add(&mut self, previous: Metrics, current: Metrics, seconds: i64) {
        // Hold the previous power until the next sample. An absent endpoint leaves a gap.
        for (total, previous, current, direction) in [
            (&mut self.pv, previous.pv_w, current.pv_w, 1.0),
            (&mut self.load, previous.load_w, current.load_w, 1.0),
            (&mut self.grid_import, previous.grid_w, current.grid_w, 1.0),
            (&mut self.grid_export, previous.grid_w, current.grid_w, -1.0),
            (
                &mut self.battery_charge,
                previous.battery_w,
                current.battery_w,
                -1.0,
            ),
            (
                &mut self.battery_discharge,
                previous.battery_w,
                current.battery_w,
                1.0,
            ),
        ] {
            if let (Some(watts), Some(_)) = (previous, current) {
                *total.kwh.get_or_insert(0.0) +=
                    (watts * direction).max(0.0) * seconds as f64 / 3_600_000.0;
                total.covered_seconds += seconds;
            }
        }
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before 1970")
        .as_secs() as i64
}

pub fn demo(timestamp: i64) -> Sample {
    use std::f64::consts::PI;
    let hour = (timestamp + 7200).rem_euclid(DAY) as f64 / 3600.0;
    let pv = ((hour - 6.0) * PI / 12.0).sin().max(0.0);
    let pv_w = (pv * (4000.0 + 300.0 * (hour * 8.0).sin())).round();
    let load_w =
        (680.0 + 110.0 * (hour * 3.0).sin() + 600.0 * (1.0 - (hour - 19.0).abs()).max(0.0)).round();
    let battery_w = if pv_w > load_w {
        (load_w - pv_w).max(-1200.0)
    } else {
        (load_w - pv_w).min(550.0)
    };
    Sample {
        version: VERSION,
        source: "demo".into(),
        timestamp,
        metrics: Metrics {
            pv_w: Some(pv_w),
            load_w: Some(load_w),
            battery_w: Some(battery_w),
            grid_w: Some(load_w - pv_w - battery_w),
            soc_pct: Some((63.0 + 28.0 * ((hour - 10.0) * PI / 12.0).sin()).round()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_keeps_direction_and_excludes_a_gap() -> Result<()> {
        let mut store = Store::memory()?;
        let start = now() - 180;
        for (offset, grid) in [(0, 1800.0), (20, -3600.0), (40, -3600.0), (120, 0.0)] {
            let mut sample = demo(start + offset);
            sample.metrics.grid_w = Some(grid);
            store.put(&sample)?;
        }
        let energy = store.energy(start + 5, start + 120)?;
        assert_eq!(energy.grid_import.covered_seconds, 35);
        assert_eq!(energy.grid_import.kwh, Some(0.0075));
        assert_eq!(energy.grid_export.kwh, Some(0.02));
        let mut foreign = demo(start + 5);
        foreign.source = "another".into();
        assert!(store.put(&foreign).is_err());
        assert_eq!(store.latest()?.unwrap().timestamp, start + 120);
        Ok(())
    }
}
