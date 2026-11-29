//! Durable identity store backed by SQLite.
//!
//! Named participants persist across restarts. Each participant has a stable
//! `member_id`, `display_name`, `kind` (human/agent), and `last_seen` timestamp.
//!
//! The table schema:
//!
//! ```sql
//! CREATE TABLE participants (
//!     member_id   TEXT PRIMARY KEY,
//!     display_name TEXT NOT NULL,
//!     kind        TEXT NOT NULL CHECK(kind IN ('human', 'agent')),
//!     last_seen   TEXT NOT NULL
//! );
//! ```

use rusqlite::{Connection, Result as SqlResult};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// A registered participant with durable identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Participant {
    pub member_id: String,
    pub display_name: String,
    pub kind: String,
    pub last_seen: u64,
}

impl Participant {
    /// Create a new participant record.
    pub fn new(member_id: &str, display_name: &str, kind: &str) -> Self {
        Self {
            member_id: member_id.to_string(),
            display_name: display_name.to_string(),
            kind: kind.to_string(),
            last_seen: now_epoch(),
        }
    }

    /// Update the last_seen timestamp.
    pub fn refresh_seen(&mut self) {
        self.last_seen = now_epoch();
    }
}

/// SQLite-backed identity store.
///
/// The inner Connection is protected by a tokio RwLock so the store can be
/// shared across async tasks. rusqlite::Connection is !Send, so all access
/// goes through the lock on the current tokio runtime thread.
pub struct IdentityStore {
    conn: std::sync::Mutex<Connection>,
}

impl IdentityStore {
    /// Open or create the identity database at the given path.
    pub fn open(path: &Path) -> SqlResult<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS participants (
                member_id   TEXT PRIMARY KEY,
                display_name TEXT NOT NULL,
                kind        TEXT NOT NULL CHECK(kind IN ('human', 'agent')),
                last_seen   INTEGER NOT NULL
            );",
        )?;
        Ok(Self {
            conn: std::sync::Mutex::new(conn),
        })
    }

    /// Register or update a participant.
    pub fn upsert(&self, participant: &mut Participant) -> SqlResult<()> {
        participant.refresh_seen();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO participants (member_id, display_name, kind, last_seen)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(member_id) DO UPDATE SET
                 display_name = excluded.display_name,
                 kind = excluded.kind,
                 last_seen = excluded.last_seen",
            rusqlite::params![
                &participant.member_id,
                &participant.display_name,
                &participant.kind,
                participant.last_seen,
            ],
        )?;
        Ok(())
    }

    /// Look up a participant by member_id. Returns None if not found.
    pub fn get(&self, member_id: &str) -> SqlResult<Option<Participant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT member_id, display_name, kind, last_seen FROM participants WHERE member_id = ?1",
        )?;
        let row = stmt.query_row(rusqlite::params![member_id], |row| {
            Ok(Participant {
                member_id: row.get(0)?,
                display_name: row.get(1)?,
                kind: row.get(2)?,
                last_seen: row.get(3)?,
            })
        });
        match row {
            Ok(p) => Ok(Some(p)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// List all registered participants.
    pub fn list(&self) -> SqlResult<Vec<Participant>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT member_id, display_name, kind, last_seen FROM participants ORDER BY member_id",
        )?;
        let rows = stmt.query_map(rusqlite::params![], |row| {
            Ok(Participant {
                member_id: row.get(0)?,
                display_name: row.get(1)?,
                kind: row.get(2)?,
                last_seen: row.get(3)?,
            })
        })?;
        let mut participants = Vec::new();
        for r in rows {
            participants.push(r?);
        }
        Ok(participants)
    }

    /// Check if a participant exists.
    pub fn exists(&self, member_id: &str) -> SqlResult<bool> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM participants WHERE member_id = ?1",
            rusqlite::params![member_id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }
}

fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_db() -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("rusty_bus_identity_test_{}", uuid::Uuid::new_v4()));
        let path = dir.join("test.db");
        fs::create_dir_all(&dir).unwrap();
        (dir, path)
    }

    #[test]
    fn test_upsert_and_get() {
        let (_dir, path) = temp_db();
        let store = IdentityStore::open(&path).unwrap();
        let mut p = Participant::new("test-agent", "Test Agent", "agent");
        store.upsert(&mut p).unwrap();
        let found = store.get("test-agent").unwrap().unwrap();
        assert_eq!(found.member_id, "test-agent");
        assert_eq!(found.display_name, "Test Agent");
        assert_eq!(found.kind, "agent");
    }

    #[test]
    fn test_get_nonexistent() {
        let (_dir, path) = temp_db();
        let store = IdentityStore::open(&path).unwrap();
        let found = store.get("nonexistent").unwrap();
        assert!(found.is_none());
    }

    #[test]
    fn test_list() {
        let (_dir, path) = temp_db();
        let store = IdentityStore::open(&path).unwrap();
        let mut a = Participant::new("a", "A", "agent");
        store.upsert(&mut a).unwrap();
        let mut b = Participant::new("b", "B", "human");
        store.upsert(&mut b).unwrap();
        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn test_exists() {
        let (_dir, path) = temp_db();
        let store = IdentityStore::open(&path).unwrap();
        assert!(!store.exists("x").unwrap());
        let mut x = Participant::new("x", "X", "agent");
        store.upsert(&mut x).unwrap();
        assert!(store.exists("x").unwrap());
    }

    #[test]
    fn test_refresh_seen() {
        let (_dir, path) = temp_db();
        let store = IdentityStore::open(&path).unwrap();
        let mut p = Participant::new("r", "R", "agent");
        let first_seen = p.last_seen;
        std::thread::sleep(Duration::from_secs(1));
        p.refresh_seen();
        assert!(p.last_seen > first_seen);
        store.upsert(&mut p).unwrap();
        let found = store.get("r").unwrap().unwrap();
        assert_eq!(found.last_seen, p.last_seen);
    }
}
