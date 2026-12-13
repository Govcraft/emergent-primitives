//! Durable state and transactional outbox owned by one handler actor.

use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::Value;

use crate::{Message, Result, State};

#[derive(Debug)]
pub(crate) struct Store {
    db: Connection,
    // Drop the connection before releasing ownership. Never unlink a live lock file.
    _lock: File,
}

impl Store {
    pub(crate) fn open(path: &Path, identity: &str) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !path.try_exists()? {
            // SQLite also derives WAL permissions from the database file.
            match File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
            {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let path = path.canonicalize()?;
        // A hard link would give one database two independent lock and WAL files.
        if path.metadata()?.nlink() != 1 {
            return Err(format!(
                "state {} must have a single filesystem link",
                path.display()
            )
            .into());
        }
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path.with_added_extension("lock"))?;
        lock.try_lock()
            .map_err(|e| format!("cannot lock state {}: {e}", path.display()))?;

        let mut db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let journal: String =
            db.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !journal.eq_ignore_ascii_case("wal") {
            return Err(format!("state {} requires SQLite WAL mode", path.display()).into());
        }
        db.pragma_update(None, "synchronous", "FULL")?;

        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS handler (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                identity TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS entries (
                recency INTEGER PRIMARY KEY,
                key TEXT NOT NULL UNIQUE,
                state TEXT NOT NULL,
                deadline_ms BLOB
            );
            CREATE INDEX IF NOT EXISTS deadlines ON entries(deadline_ms)
                WHERE deadline_ms IS NOT NULL;
            CREATE TABLE IF NOT EXISTS receipts (id TEXT PRIMARY KEY) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                message TEXT NOT NULL
            );",
        )?;
        tx.execute("INSERT OR IGNORE INTO handler VALUES (1, ?1)", [identity])?;
        let owner: String =
            tx.query_row("SELECT identity FROM handler WHERE id = 1", [], |row| {
                row.get(0)
            })?;
        if owner != identity {
            return Err(format!(
                "state {} belongs to a different handler configuration",
                path.display()
            )
            .into());
        }
        tx.commit()?;
        Ok(Self { db, _lock: lock })
    }

    /// Reading state never refreshes its eviction priority.
    pub(crate) fn get(&self, key: &Value) -> Result<Option<Value>> {
        let state: Option<String> = self
            .db
            .query_row(
                "SELECT state FROM entries WHERE key = ?1",
                [serde_json::to_string(key)?],
                |row| row.get(0),
            )
            .optional()?;
        state.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
    }

    pub(crate) fn next_due(&self) -> Result<Option<(u64, Value)>> {
        // Big-endian bytes preserve unsigned deadline order in SQLite's B-tree.
        let due: Option<([u8; 8], String)> = self
            .db
            .query_row(
                "SELECT deadline_ms, key FROM entries WHERE deadline_ms IS NOT NULL
                 ORDER BY deadline_ms, recency LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        due.map(|(ms, key)| Ok((u64::from_be_bytes(ms), serde_json::from_str(&key)?)))
            .transpose()
    }

    /// Apply the transition and queue its complete output batch atomically.
    pub(crate) fn commit(
        &mut self,
        key: &Value,
        state: &State,
        outputs: &[Message],
        max_keys: Option<usize>,
        receipt: Option<&str>,
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        if let Some(id) = receipt
            && tx.execute("INSERT OR IGNORE INTO receipts VALUES (?1)", [id])? == 0
        {
            return Ok(());
        }
        let mut evicted = 0;
        match state {
            State::Keep => {}
            State::Remove => {
                tx.execute(
                    "DELETE FROM entries WHERE key = ?1",
                    [serde_json::to_string(key)?],
                )?;
            }
            State::Put(value, deadline) => {
                // Replacing allocates a fresh rowid, even for two puts in one millisecond.
                tx.execute(
                    "INSERT OR REPLACE INTO entries(key, state, deadline_ms) VALUES (?1, ?2, ?3)",
                    params![
                        serde_json::to_string(key)?,
                        serde_json::to_string(value)?,
                        deadline.map(u64::to_be_bytes)
                    ],
                )?;
                if let Some(limit) = max_keys {
                    if limit == 0 {
                        return Err("max_keys must be positive".into());
                    }
                    let count: i64 =
                        tx.query_row("SELECT count(*) FROM entries", [], |row| row.get(0))?;
                    if let Ok(limit) = i64::try_from(limit)
                        && count > limit
                    {
                        evicted = tx.execute(
                            "DELETE FROM entries WHERE recency IN
                             (SELECT recency FROM entries ORDER BY recency LIMIT ?1)",
                            [count - limit],
                        )?;
                    }
                }
            }
        }
        for output in outputs {
            tx.execute(
                "INSERT INTO outbox(message) VALUES (?1)",
                [serde_json::to_string(output)?],
            )?;
        }
        tx.commit()?;
        if evicted > 0 {
            eprintln!("max_keys reached, evicted {evicted} least recently used state entries");
        }
        Ok(())
    }

    /// Return the oldest unacknowledged envelope without consuming it.
    pub(crate) fn pending(&self) -> Result<Option<(i64, Message)>> {
        let next: Option<(i64, String)> = self
            .db
            .query_row(
                "SELECT id, message FROM outbox ORDER BY id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        next.map(|(id, message)| Ok((id, serde_json::from_str(&message)?)))
            .transpose()
    }

    /// Idempotent even after the queue drains because row IDs are never reused.
    pub(crate) fn ack(&mut self, id: i64) -> Result<()> {
        self.db.execute("DELETE FROM outbox WHERE id = ?1", [id])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn excludes_other_owners_and_refuses_a_different_configuration() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("nested/state.db");
        let alias = dir.path().join("alias");
        let store = Store::open(&path, "join")?;
        std::os::unix::fs::symlink(&path, &alias)?;
        assert!(Store::open(&alias, "join").is_err());
        let hard_link = dir.path().join("second-name");
        fs::hard_link(&path, &hard_link)?;
        assert!(Store::open(&hard_link, "join").is_err());
        fs::remove_file(hard_link)?;
        drop(store);
        assert!(Store::open(&path, "timer").is_err());
        Store::open(&path, "join")?;
        Ok(())
    }

    #[test]
    fn receipts_prevent_double_accounting_across_restart() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("budget.db");
        let key = json!(["team"]);
        for spend in [1, 2] {
            let mut store = Store::open(&path, "budget")?;
            store.commit(
                &key,
                &State::Put(json!(spend), None),
                &[Message::new("budget.recorded")],
                None,
                Some("same-id"),
            )?;
        }
        let mut store = Store::open(&path, "budget")?;
        assert_eq!(store.get(&key)?, Some(json!(1)));
        let (id, _) = store.pending()?.ok_or("missing output")?;
        store.ack(id)?;
        assert!(store.pending()?.is_none());
        Ok(())
    }

    #[test]
    fn failed_batch_rolls_back_eviction_state_and_prior_outputs() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path, "once")?;
        let original = json!(["A"]);
        let new = json!(["B"]);
        store.commit(
            &original,
            &State::Put(json!(1), Some(10)),
            &[],
            Some(1),
            None,
        )?;
        store.db.execute_batch(
            "CREATE TEMP TRIGGER fail_second BEFORE INSERT ON outbox
             WHEN (SELECT count(*) FROM outbox) = 1
             BEGIN SELECT RAISE(ABORT, 'second insert failed'); END;",
        )?;
        let outputs = [Message::new("once.first"), Message::new("once.changed")];
        let result = store.commit(
            &new,
            &State::Put(json!(2), Some(5)),
            &outputs,
            Some(1),
            Some("replay"),
        );
        assert!(result.is_err_and(|e| e.to_string().contains("second insert failed")));
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM receipts", [], |row| row
                    .get::<_, i64>(0))?,
            0
        );
        drop(store);
        let store = Store::open(&path, "once")?;
        assert_eq!(store.get(&original)?, Some(json!(1)));
        assert_eq!(store.get(&new)?, None);
        assert_eq!(store.next_due()?, Some((10, original)));
        assert!(store.pending()?.is_none());
        Ok(())
    }

    #[test]
    fn replays_unacknowledged_envelopes_in_commit_order() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path, "timer")?;
        let key = json!(["A", 42]);
        let outputs = [
            Message::new("timer.changed").with_payload(json!({"key": key})),
            Message::new("timer.fired"),
            Message::new("timer.late"),
        ];
        store.commit(
            &key,
            &State::Put(json!("armed"), None),
            &outputs[..2],
            None,
            None,
        )?;
        store.commit(&key, &State::Keep, &outputs[2..], None, None)?;
        let (id, first) = store.pending()?.ok_or("missing first message")?;
        assert_eq!(first.id, outputs[0].id);
        drop(store);

        for expected in outputs {
            let mut store = Store::open(&path, "timer")?;
            let (row, message) = store.pending()?.ok_or("missing queued message")?;
            assert_eq!(
                serde_json::to_value(message)?,
                serde_json::to_value(expected)?
            );
            store.ack(row)?;
        }
        let mut store = Store::open(&path, "timer")?;
        assert!(store.pending()?.is_none());
        assert_eq!(store.get(&key)?, Some(json!("armed")));
        store.commit(
            &key,
            &State::Remove,
            &[Message::new("timer.reset")],
            None,
            None,
        )?;
        store.ack(id)?;
        assert!(store.get(&key)?.is_none());
        assert!(store.pending()?.is_some());
        Ok(())
    }

    #[test]
    fn lru_survives_reopen_and_only_puts_refresh_recency() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("state.db");
        let mut store = Store::open(&path, "once")?;
        let a = json!(["1"]);
        let b = json!([1]);
        let c = json!(["C"]);
        for key in [&a, &b, &a] {
            store.commit(key, &State::Put(key.clone(), None), &[], Some(2), None)?;
        }
        drop(store);
        let mut store = Store::open(&path, "once")?;
        assert_eq!(store.get(&b)?, Some(b.clone()));
        store.commit(&b, &State::Keep, &[], Some(1), None)?;
        assert_eq!(store.get(&a)?, Some(a.clone()));
        assert_eq!(store.get(&b)?, Some(b.clone()));
        store.commit(&c, &State::Put(c.clone(), None), &[], Some(2), None)?;
        assert_eq!(store.get(&b)?, None);
        assert_eq!(store.get(&a)?, Some(a));
        assert_eq!(store.get(&c)?, Some(c));
        Ok(())
    }

    #[test]
    fn deadlines_follow_replacements_and_cancellation() -> Result<()> {
        let dir = tempdir()?;
        let mut store = Store::open(&dir.path().join("state.db"), "timer")?;
        let a = json!(["A"]);
        let b = json!(["B"]);
        store.commit(&a, &State::Put(json!(1), Some(20)), &[], None, None)?;
        store.commit(&b, &State::Put(json!(2), Some(10)), &[], None, None)?;
        assert_eq!(store.next_due()?, Some((10, b.clone())));
        store.commit(&b, &State::Put(json!(3), Some(u64::MAX)), &[], None, None)?;
        assert_eq!(store.next_due()?, Some((20, a.clone())));
        store.commit(&a, &State::Remove, &[], None, None)?;
        assert_eq!(store.next_due()?, Some((u64::MAX, b.clone())));
        store.commit(&b, &State::Put(json!(4), None), &[], None, None)?;
        assert_eq!(store.next_due()?, None);
        Ok(())
    }
}
