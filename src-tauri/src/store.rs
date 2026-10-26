use crate::stats::WindowStats;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub ts: i64,
    pub level: String,
    pub kind: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct MinutePoint {
    pub ts: i64,
    pub role: String,
    pub avg: Option<f64>,
    pub loss: f64,
}

pub struct Store(Mutex<Connection>);

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let c = Connection::open(path)?;
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS minute(ts INTEGER, role TEXT, sent INTEGER, recv INTEGER,
               avg REAL, min REAL, max REAL, jitter REAL, PRIMARY KEY(ts, role));
             CREATE TABLE IF NOT EXISTS traffic(ts INTEGER PRIMARY KEY, rx INTEGER, tx INTEGER);
             CREATE TABLE IF NOT EXISTS routes(ts INTEGER, dest TEXT, hops TEXT);
             CREATE TABLE IF NOT EXISTS events(ts INTEGER, level TEXT, kind TEXT, message TEXT);
             CREATE TABLE IF NOT EXISTS lookups(ip TEXT PRIMARY KEY, ts INTEGER, data TEXT);
             CREATE TABLE IF NOT EXISTS neighbours(ts INTEGER, asn INTEGER, source TEXT, data TEXT);
             CREATE TABLE IF NOT EXISTS pauses(ts INTEGER, end_ts INTEGER);
             CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY, value TEXT);",
        )?;
        if !c.prepare("SELECT 1 FROM pragma_table_info('routes') WHERE name = 'source'")?.exists([])? {
            c.execute_batch("ALTER TABLE routes ADD COLUMN source TEXT")?;
        }
        Ok(Self(Mutex::new(c)))
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
        let c = self.0.lock().unwrap();
        f(&c).map_err(|e| eprintln!("store: {e}")).ok()
    }

    pub fn insert_minute(&self, ts: i64, role: &str, st: &WindowStats) {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO minute VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![ts, role, st.sent, st.recv, st.avg, st.min, st.max, st.jitter],
            )
        });
    }

    pub fn insert_traffic(&self, ts: i64, rx: u64, tx: u64) {
        self.with(|c| c.execute("INSERT OR REPLACE INTO traffic VALUES (?1,?2,?3)", params![ts, rx as i64, tx as i64]));
    }

    pub fn insert_route(&self, ts: i64, dest: &str, hops_json: &str) {
        self.with(|c| c.execute("INSERT INTO routes VALUES (?1,?2,?3,NULL)", params![ts, dest, hops_json]));
    }

    pub fn insert_event(&self, e: &Event) {
        self.with(|c| c.execute("INSERT INTO events VALUES (?1,?2,?3,?4)", params![e.ts, e.level, e.kind, e.message]));
    }

    pub fn events(&self, limit: u32) -> Vec<Event> {
        self.with(|c| {
            let mut st = c.prepare("SELECT ts, level, kind, message FROM events ORDER BY ts DESC LIMIT ?1")?;
            let rows = st.query_map([limit], |r| {
                Ok(Event { ts: r.get(0)?, level: r.get(1)?, kind: r.get(2)?, message: r.get(3)? })
            })?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    pub fn minutes(&self, since: i64) -> Vec<MinutePoint> {
        self.with(|c| {
            let mut st = c.prepare("SELECT ts, role, avg, sent, recv FROM minute WHERE ts >= ?1 ORDER BY ts")?;
            let rows = st.query_map([since], |r| {
                let sent: i64 = r.get(3)?;
                let recv: i64 = r.get(4)?;
                let loss = if sent > 0 { 100.0 * (sent - recv) as f64 / sent as f64 } else { 0.0 };
                Ok(MinutePoint { ts: r.get(0)?, role: r.get(1)?, avg: r.get(2)?, loss })
            })?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    pub fn traffic(&self, since: i64) -> Vec<(i64, u64, u64)> {
        self.with(|c| {
            let mut st = c.prepare("SELECT ts, rx, tx FROM traffic WHERE ts >= ?1 ORDER BY ts")?;
            let rows = st.query_map([since], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64)))?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    pub fn routes(&self, dest: &str) -> Vec<(i64, Option<String>, String)> {
        self.with(|c| {
            let mut st = c.prepare("SELECT ts, source, hops FROM routes WHERE dest = ?1 ORDER BY ts")?;
            let rows = st.query_map([dest], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    pub fn insert_pause(&self, start: i64, end: i64) {
        self.with(|c| c.execute("INSERT INTO pauses VALUES (?1,?2)", params![start, end]));
    }

    pub fn pauses(&self, since: i64) -> Vec<(i64, i64)> {
        self.with(|c| {
            let mut st = c.prepare("SELECT ts, end_ts FROM pauses WHERE end_ts >= ?1 ORDER BY ts")?;
            let rows = st.query_map([since], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    pub fn insert_neighbours(&self, ts: i64, asn: u32, data: &str) {
        self.with(|c| c.execute("INSERT INTO neighbours VALUES (?1,?2,NULL,?3)", params![ts, asn, data]));
    }

    pub fn neighbours(&self, asn: u32) -> Vec<(i64, Option<String>, String)> {
        self.with(|c| {
            let mut st = c.prepare("SELECT ts, source, data FROM neighbours WHERE asn = ?1 ORDER BY ts")?;
            let rows = st.query_map([asn], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    pub fn get_lookup(&self, ip: &str, since: i64) -> Option<String> {
        self.with(|c| {
            c.query_row("SELECT data FROM lookups WHERE ip = ?1 AND ts >= ?2", params![ip, since], |r| r.get(0)).optional()
        })
        .flatten()
    }

    pub fn put_lookup(&self, ip: &str, ts: i64, data: &str) {
        self.with(|c| c.execute("INSERT OR REPLACE INTO lookups VALUES (?1,?2,?3)", params![ip, ts, data]));
    }

    pub fn setting(&self, key: &str) -> Option<String> {
        self.with(|c| c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).optional()).flatten()
    }

    pub fn set_setting(&self, key: &str, value: Option<&str>) {
        self.with(|c| match value {
            Some(v) => c.execute("INSERT OR REPLACE INTO settings VALUES (?1,?2)", params![key, v]),
            None => c.execute("DELETE FROM settings WHERE key = ?1", [key]),
        });
    }

    pub fn telemetry(&self) -> bool {
        self.setting("telemetry").as_deref() != Some("off")
    }

    pub fn set_telemetry(&self, on: bool) {
        self.set_setting("telemetry", Some(if on { "on" } else { "off" }));
    }

    // Lookup and neighbour JSON: the ISP, AS and IX names this app has learned about the user's network.
    pub fn network_blobs(&self) -> Vec<String> {
        self.with(|c| {
            let mut st = c.prepare("SELECT data FROM lookups UNION ALL SELECT data FROM neighbours")?;
            let rows = st.query_map([], |r| r.get(0))?;
            rows.collect()
        })
        .unwrap_or_default()
    }

    // Routes and neighbour snapshots are written only on change, so they are tiny and kept a year.
    pub fn prune(&self, now: i64) {
        const DAY: i64 = 24 * 3600 * 1000;
        self.with(|c| {
            for (t, days) in [("minute", 7), ("traffic", 7), ("events", 7), ("lookups", 7), ("pauses", 7), ("routes", 365), ("neighbours", 365)] {
                c.execute(&format!("DELETE FROM {t} WHERE ts < ?1"), [now - days * DAY])?;
            }
            Ok(())
        });
    }
}

// Random UUIDv4, generated once. No hardware identifiers. It lives in a file next to the database so
// that reports from before SQLite opens, or when it cannot, carry the same ID. Installs that kept it
// in SQLite keep their ID.
pub fn device_id(dir: &Path, store: Option<&Store>) -> String {
    let path = dir.join("device-id");
    if let Some(id) = std::fs::read_to_string(&path).ok().map(|s| s.trim().to_string()).filter(|s| is_uuid(s)) {
        return id;
    }
    let id = store.and_then(|s| s.setting("device_id")).filter(|s| is_uuid(s)).unwrap_or_else(uuid_v4);
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, &id)) {
        eprintln!("store: {}: {e}", path.display());
    }
    id
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && s.bytes().enumerate().all(|(i, b)| if [8, 13, 18, 23].contains(&i) { b == b'-' } else { b.is_ascii_hexdigit() })
}

fn uuid_v4() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_prune() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        let st = WindowStats { sent: 60, recv: 57, avg: Some(8.0), ..Default::default() };
        s.insert_minute(1000, "cloudflare", &st);
        s.insert_minute(2000, "cloudflare", &st);
        s.insert_event(&Event { ts: 1500, level: "warn".into(), kind: "status".into(), message: "x".into() });
        let m = s.minutes(0);
        assert_eq!(m.len(), 2);
        assert!((m[0].loss - 5.0).abs() < 1e-9);
        s.insert_route(1000, "google", "[]");
        let week = 7 * 24 * 3600 * 1000;
        s.prune(week + 1800);
        assert_eq!(s.minutes(0).len(), 1);
        assert!(s.events(10).is_empty());
        assert_eq!(s.routes("google").len(), 1);
        s.insert_pause(10, 20);
        s.insert_pause(week + 1000, week + 5000);
        assert_eq!(s.pauses(week), vec![(week + 1000, week + 5000)]);
        s.prune(2 * week + 2000);
        assert!(s.pauses(0).is_empty());
    }

    #[test]
    fn settings_and_device_id() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        assert!(s.telemetry());
        s.set_telemetry(false);
        assert!(!s.telemetry());
        s.set_telemetry(true);
        assert!(s.telemetry());

        let dir = std::env::temp_dir().join(format!("netwidget-device-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = device_id(&dir, None);
        assert!(is_uuid(&id));
        assert_eq!(&id[14..15], "4");
        assert!("89ab".contains(&id[19..20]));
        assert_eq!(device_id(&dir, Some(&s)), id, "the file wins, also over SQLite");
        assert_eq!(std::fs::read_to_string(dir.join("device-id")).unwrap(), id);

        std::fs::remove_file(dir.join("device-id")).unwrap();
        let old = "0f8fad5b-d9cb-469f-a165-70867728950e";
        s.set_setting("device_id", Some(old));
        assert_eq!(device_id(&dir, Some(&s)), old, "migrated from SQLite");
        assert_eq!(device_id(&dir, None), old);
        std::fs::write(dir.join("device-id"), "garbage").unwrap();
        assert_ne!(device_id(&dir, None), "garbage");
        let _ = std::fs::remove_dir_all(dir);
        s.set_setting("k", Some("v"));
        assert_eq!(s.setting("k").as_deref(), Some("v"));
        s.set_setting("k", None);
        assert_eq!(s.setting("k"), None);
    }
}
