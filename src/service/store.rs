use super::Snapshot;
use crate::http::CooldownStore;
use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, Utc};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, params};
use std::{fs::File, path::Path, sync::Mutex};

pub struct Store {
    connection: Mutex<Connection>,
    _lock: File,
}
impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.try_lock_exclusive()
            .context("another catalog process owns this database")?;
        let conn = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            std::fs::set_permissions(
                path.with_extension("lock"),
                std::fs::Permissions::from_mode(0o600),
            )?;
        }
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(
            version <= 1,
            "catalog database was written by a newer service"
        );
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS snapshots(source TEXT NOT NULL, \
                generation TEXT PRIMARY KEY, fingerprint TEXT NOT NULL, published TEXT NOT NULL, \
                snapshot TEXT NOT NULL, raw TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS cooldowns(bucket TEXT PRIMARY KEY, until_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS inventory(key TEXT PRIMARY KEY, value TEXT NOT NULL, \
                until_ms INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS schedule(source TEXT PRIMARY KEY, due_ms INTEGER NOT NULL);")?;
        conn.execute_batch("PRAGMA user_version=1;")?;
        Ok(Self {
            connection: Mutex::new(conn),
            _lock: lock,
        })
    }
    pub fn load(&self, source: &str, fingerprint: &str) -> Result<Option<Snapshot>> {
        let json: Option<String> = self
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT snapshot FROM snapshots WHERE source=?1 AND fingerprint=?2 \
                 ORDER BY published DESC LIMIT 1",
                params![source, fingerprint],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|j| serde_json::from_str(&j).map_err(Into::into))
            .transpose()
    }
    pub fn publish(&self, snapshot: &Snapshot) -> Result<()> {
        let json = serde_json::to_string(snapshot)?;
        let mut conn = self.connection.lock().unwrap();
        let tx = conn.transaction()?;
        // Nothing reads raw provider events back, so new generations leave the
        // column empty. It stays so that older binaries can open the database.
        tx.execute(
            "INSERT INTO snapshots VALUES(?1,?2,?3,?4,?5,'')",
            params![
                snapshot.source,
                snapshot.id,
                snapshot.fingerprint,
                snapshot.published_at.to_rfc3339(),
                json
            ],
        )?;
        tx.execute(
            "DELETE FROM snapshots WHERE source=?1 AND generation NOT IN \
             (SELECT generation FROM snapshots WHERE source=?1 ORDER BY published DESC LIMIT 2)",
            [&snapshot.source],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn due(&self, source: &str) -> Result<Option<DateTime<Utc>>> {
        let millis: Option<i64> = self
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT due_ms FROM schedule WHERE source=?1",
                [source],
                |r| r.get(0),
            )
            .optional()?;
        Ok(millis.and_then(DateTime::from_timestamp_millis))
    }
    pub fn schedule(&self, source: &str, due: DateTime<Utc>) -> Result<()> {
        self.connection.lock().unwrap().execute(
            "INSERT INTO schedule VALUES(?1,?2) \
             ON CONFLICT(source) DO UPDATE SET due_ms=excluded.due_ms",
            params![source, due.timestamp_millis()],
        )?;
        Ok(())
    }
}
impl CooldownStore for Store {
    fn cached(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM inventory WHERE key=?1 AND until_ms>?2",
                params![key, Utc::now().timestamp_millis()],
                |row| row.get(0),
            )
            .optional()?)
    }
    fn cache(&self, key: &str, value: &str, until: DateTime<Utc>) -> Result<()> {
        let mut conn = self.connection.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM inventory WHERE until_ms<=?1",
            [Utc::now().timestamp_millis()],
        )?;
        tx.execute(
            "INSERT INTO inventory VALUES(?1,?2,?3) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value,until_ms=excluded.until_ms",
            params![key, value, until.timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(())
    }
    fn cooldown(&self, key: &str) -> Result<Option<DateTime<Utc>>> {
        let millis: Option<i64> = self
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT until_ms FROM cooldowns WHERE bucket=?1",
                [key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(millis.and_then(DateTime::from_timestamp_millis))
    }
    fn set_cooldown(&self, key: &str, until: DateTime<Utc>) -> Result<()> {
        self.connection.lock().unwrap().execute(
            "INSERT INTO cooldowns VALUES(?1,?2) \
             ON CONFLICT(bucket) DO UPDATE SET until_ms=MAX(until_ms,excluded.until_ms)",
            params![key, until.timestamp_millis()],
        )?;
        Ok(())
    }
}
