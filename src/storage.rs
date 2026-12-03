//! SQLite-backed session and message persistence.
//!
//! Connections run in WAL mode with a busy timeout and foreign keys enabled.
//! The schema is versioned via `PRAGMA user_version` (currently 1). Timestamps
//! are Unix epoch seconds. Retention policy is applied by the caller through
//! [`Storage::purge_expired`]; `retention_days == 0` means the caller should
//! use [`Storage::open_in_memory`] instead of a file.

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{KeyAiError, Result};

/// Current schema version written to `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA_V1: &str = "
BEGIN;
CREATE TABLE IF NOT EXISTS sessions (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at     INTEGER NOT NULL,
    last_active_at INTEGER NOT NULL,
    title          TEXT,
    provider       TEXT NOT NULL,
    model          TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    role        TEXT NOT NULL,
    content     TEXT NOT NULL,
    tool_name   TEXT,
    tool_args   TEXT,
    tool_result TEXT,
    created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id, id);
CREATE INDEX IF NOT EXISTS idx_sessions_last_active ON sessions(last_active_at);
PRAGMA user_version = 1;
COMMIT;
";

/// One persisted chat session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub id: i64,
    pub created_at: i64,
    pub last_active_at: i64,
    pub title: Option<String>,
    pub provider: String,
    pub model: String,
}

/// One persisted message (user, assistant, system, or tool exchange).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageRow {
    pub id: i64,
    pub session_id: i64,
    pub role: String,
    pub content: String,
    pub tool_name: Option<String>,
    pub tool_args: Option<String>,
    pub tool_result: Option<String>,
    pub created_at: i64,
}

/// A handle to the session database.
pub struct Storage {
    conn: Connection,
}

fn storage_err(e: rusqlite::Error) -> KeyAiError {
    KeyAiError::Storage(e.to_string())
}

/// Current Unix epoch seconds.
pub fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

impl Storage {
    /// Open (creating if needed) the database at `path`. The parent directory
    /// is created if missing.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path).map_err(storage_err)?;
        Self::init(conn)
    }

    /// Open a private in-memory database (used when retention is 0 days).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(storage_err)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(storage_err)?;
        conn.pragma_update(None, "busy_timeout", 5000)
            .map_err(storage_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(storage_err)?;
        migrate(&conn)?;
        Ok(Self { conn })
    }

    /// Create a session and return its id.
    pub fn create_session(&self, provider: &str, model: &str) -> Result<i64> {
        let now = now_ts();
        self.conn
            .execute(
                "INSERT INTO sessions (created_at, last_active_at, provider, model)
                 VALUES (?1, ?1, ?2, ?3)",
                params![now, provider, model],
            )
            .map_err(storage_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Append a message; returns the message id. Tool fields are optional and
    /// used for tool-call/tool-result messages. Fails if the session does not
    /// exist (foreign keys are enforced).
    pub fn append_message(
        &self,
        session_id: i64,
        role: &str,
        content: &str,
        tool_name: Option<&str>,
        tool_args: Option<&str>,
        tool_result: Option<&str>,
    ) -> Result<i64> {
        if role.is_empty() {
            return Err(KeyAiError::Storage("message role must not be empty".into()));
        }
        self.conn
            .execute(
                "INSERT INTO messages
                    (session_id, role, content, tool_name, tool_args, tool_result, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    session_id,
                    role,
                    content,
                    tool_name,
                    tool_args,
                    tool_result,
                    now_ts()
                ],
            )
            .map_err(storage_err)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Set the session title from its first user message, trimmed and
    /// truncated to 60 characters. No-op if the title is already set, there
    /// is no user message yet, or the trimmed prompt is empty.
    pub fn set_title_from_first_prompt(&self, session_id: i64) -> Result<()> {
        let first: Option<String> = self
            .conn
            .query_row(
                "SELECT content FROM messages
                 WHERE session_id = ?1 AND role = 'user'
                 ORDER BY id ASC LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_err)?;
        let Some(text) = first else {
            return Ok(());
        };
        // chars() (not bytes) so truncation never splits a UTF-8 sequence.
        let title: String = text.trim().chars().take(60).collect();
        if title.is_empty() {
            return Ok(());
        }
        self.conn
            .execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2 AND title IS NULL",
                params![title, session_id],
            )
            .map_err(storage_err)?;
        Ok(())
    }

    /// Update `last_active_at` for a session. Errors if it does not exist.
    pub fn touch_session(&self, session_id: i64, now: i64) -> Result<()> {
        let updated = self
            .conn
            .execute(
                "UPDATE sessions SET last_active_at = ?1 WHERE id = ?2",
                params![now, session_id],
            )
            .map_err(storage_err)?;
        if updated == 0 {
            return Err(KeyAiError::Storage(format!(
                "session {session_id} not found"
            )));
        }
        Ok(())
    }

    /// Most recently active sessions first.
    pub fn list_sessions(&self, limit: u32) -> Result<Vec<SessionRow>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, created_at, last_active_at, title, provider, model
                 FROM sessions ORDER BY last_active_at DESC, id DESC LIMIT ?1",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map(params![limit], |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    created_at: row.get(1)?,
                    last_active_at: row.get(2)?,
                    title: row.get(3)?,
                    provider: row.get(4)?,
                    model: row.get(5)?,
                })
            })
            .map_err(storage_err)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage_err)
    }

    /// All messages of a session in insertion order.
    pub fn load_messages(&self, session_id: i64) -> Result<Vec<MessageRow>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, session_id, role, content, tool_name, tool_args, tool_result, created_at
                 FROM messages WHERE session_id = ?1 ORDER BY id ASC",
            )
            .map_err(storage_err)?;
        let rows = stmt
            .query_map(params![session_id], |row| {
                Ok(MessageRow {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    tool_name: row.get(4)?,
                    tool_args: row.get(5)?,
                    tool_result: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })
            .map_err(storage_err)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage_err)
    }

    /// Delete a session and (via cascade) its messages. Errors if absent.
    pub fn delete_session(&self, session_id: i64) -> Result<()> {
        let deleted = self
            .conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
            .map_err(storage_err)?;
        if deleted == 0 {
            return Err(KeyAiError::Storage(format!(
                "session {session_id} not found"
            )));
        }
        Ok(())
    }

    /// Remove every session and message.
    pub fn clear_all(&self) -> Result<()> {
        self.conn
            .execute_batch("BEGIN; DELETE FROM messages; DELETE FROM sessions; COMMIT;")
            .map_err(storage_err)
    }

    /// Delete sessions whose `last_active_at` is older than
    /// `now - retention_days * 86400`; messages cascade. Returns the number
    /// of sessions deleted. `retention_days == 0` is a no-op (in-memory-only
    /// mode never persists anything to purge).
    pub fn purge_expired(&self, now: i64, retention_days: u32) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let cutoff = now - i64::from(retention_days) * 86_400;
        let deleted = self
            .conn
            .execute(
                "DELETE FROM sessions WHERE last_active_at < ?1",
                params![cutoff],
            )
            .map_err(storage_err)?;
        Ok(deleted)
    }
}

/// Bring a fresh or existing database up to [`SCHEMA_VERSION`].
fn migrate(conn: &Connection) -> Result<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(storage_err)?;
    match version {
        0 => conn.execute_batch(SCHEMA_V1).map_err(storage_err),
        SCHEMA_VERSION => Ok(()),
        newer => Err(KeyAiError::Storage(format!(
            "database schema version {newer} is newer than supported ({SCHEMA_VERSION}); \
             upgrade KeyAI"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_append_load_round_trip() {
        let s = Storage::open_in_memory().unwrap();
        let id = s
            .create_session("openrouter", "anthropic/claude-haiku-5.5")
            .unwrap();
        s.append_message(id, "user", "hello", None, None, None)
            .unwrap();
        s.append_message(
            id,
            "assistant",
            "calling a tool",
            Some("web_search"),
            Some("{\"q\":\"rust\"}"),
            None,
        )
        .unwrap();
        s.append_message(id, "tool", "", Some("web_search"), None, Some("results"))
            .unwrap();

        let msgs = s.load_messages(id).unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].content, "hello");
        assert_eq!(msgs[1].tool_name.as_deref(), Some("web_search"));
        assert_eq!(msgs[1].tool_args.as_deref(), Some("{\"q\":\"rust\"}"));
        assert_eq!(msgs[2].tool_result.as_deref(), Some("results"));
        assert!(msgs.iter().all(|m| m.session_id == id));
        assert!(msgs.windows(2).all(|w| w[0].id < w[1].id));

        let sessions = s.list_sessions(10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].provider, "openrouter");
        assert_eq!(sessions[0].title, None);
    }

    #[test]
    fn title_truncates_to_60_chars_and_trims() {
        let s = Storage::open_in_memory().unwrap();
        let id = s.create_session("p", "m").unwrap();
        let long_prompt = format!("   {}   ", "a".repeat(100));
        s.append_message(id, "user", &long_prompt, None, None, None)
            .unwrap();
        s.append_message(id, "user", "second prompt", None, None, None)
            .unwrap();
        s.set_title_from_first_prompt(id).unwrap();
        let title = s.list_sessions(1).unwrap()[0].title.clone().unwrap();
        assert_eq!(title, "a".repeat(60));

        // Unicode: truncation counts chars, not bytes.
        let id2 = s.create_session("p", "m").unwrap();
        s.append_message(id2, "user", &"é".repeat(70), None, None, None)
            .unwrap();
        s.set_title_from_first_prompt(id2).unwrap();
        let title2 = s.list_sessions(2).unwrap()[0].title.clone().unwrap();
        assert_eq!(title2.chars().count(), 60);

        // Already-set titles are not overwritten.
        s.conn
            .execute(
                "UPDATE sessions SET title = 'manual' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        s.set_title_from_first_prompt(id).unwrap();
        let sessions = s.list_sessions(10).unwrap();
        let manual = sessions.iter().find(|x| x.id == id).unwrap();
        assert_eq!(manual.title.as_deref(), Some("manual"));
    }

    #[test]
    fn title_noop_without_user_message() {
        let s = Storage::open_in_memory().unwrap();
        let id = s.create_session("p", "m").unwrap();
        s.set_title_from_first_prompt(id).unwrap();
        s.append_message(id, "assistant", "hi", None, None, None)
            .unwrap();
        s.set_title_from_first_prompt(id).unwrap();
        assert_eq!(s.list_sessions(1).unwrap()[0].title, None);
    }

    #[test]
    fn purge_deletes_only_expired_and_cascades() {
        let s = Storage::open_in_memory().unwrap();
        let now: i64 = 1_000_000_000;
        let old = s.create_session("p", "m").unwrap();
        let fresh = s.create_session("p", "m").unwrap();
        let boundary = s.create_session("p", "m").unwrap();
        s.append_message(old, "user", "old msg", None, None, None)
            .unwrap();
        s.append_message(fresh, "user", "fresh msg", None, None, None)
            .unwrap();

        let cutoff = now - 30 * 86_400;
        // Injected timestamps: older than cutoff, newer, and exactly at cutoff.
        s.conn
            .execute(
                "UPDATE sessions SET last_active_at = ?1 WHERE id = ?2",
                params![cutoff - 1, old],
            )
            .unwrap();
        s.conn
            .execute(
                "UPDATE sessions SET last_active_at = ?1 WHERE id = ?2",
                params![now, fresh],
            )
            .unwrap();
        s.conn
            .execute(
                "UPDATE sessions SET last_active_at = ?1 WHERE id = ?2",
                params![cutoff, boundary],
            )
            .unwrap();

        let purged = s.purge_expired(now, 30).unwrap();
        assert_eq!(purged, 1);
        let ids: Vec<i64> = s.list_sessions(10).unwrap().iter().map(|r| r.id).collect();
        assert!(!ids.contains(&old));
        assert!(ids.contains(&fresh));
        assert!(ids.contains(&boundary)); // exactly at cutoff survives (strict <)
                                          // Cascade removed the old session's messages.
        assert!(s.load_messages(old).unwrap().is_empty());
        assert_eq!(s.load_messages(fresh).unwrap().len(), 1);

        // retention 0 never purges.
        assert_eq!(s.purge_expired(now + 100 * 86_400, 0).unwrap(), 0);
        assert_eq!(s.list_sessions(10).unwrap().len(), 2);
    }

    #[test]
    fn delete_session_cascades_and_missing_errors() {
        let s = Storage::open_in_memory().unwrap();
        let id = s.create_session("p", "m").unwrap();
        s.append_message(id, "user", "x", None, None, None).unwrap();
        s.delete_session(id).unwrap();
        assert!(s.load_messages(id).unwrap().is_empty());
        assert!(s.delete_session(id).is_err());
        assert!(s.touch_session(id, now_ts()).is_err());
    }

    #[test]
    fn append_to_missing_session_fails_fk() {
        let s = Storage::open_in_memory().unwrap();
        assert!(s
            .append_message(999, "user", "x", None, None, None)
            .is_err());
        assert!(s.append_message(1, "", "x", None, None, None).is_err());
    }

    #[test]
    fn clear_all_empties_tables() {
        let s = Storage::open_in_memory().unwrap();
        let a = s.create_session("p", "m").unwrap();
        let b = s.create_session("p", "m").unwrap();
        s.append_message(a, "user", "x", None, None, None).unwrap();
        s.append_message(b, "user", "y", None, None, None).unwrap();
        s.clear_all().unwrap();
        assert!(s.list_sessions(10).unwrap().is_empty());
        assert!(s.load_messages(a).unwrap().is_empty());
        assert!(s.load_messages(b).unwrap().is_empty());
    }

    #[test]
    fn file_db_persists_and_migrates_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested").join("keyai.db");
        let id = {
            let s = Storage::open(&path).unwrap();
            let id = s.create_session("p", "m").unwrap();
            s.append_message(id, "user", "persisted", None, None, None)
                .unwrap();
            id
        };
        // Reopen: migration must be a no-op and data must survive.
        let s = Storage::open(&path).unwrap();
        let version: i64 = s
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert_eq!(s.load_messages(id).unwrap()[0].content, "persisted");
    }

    #[test]
    fn list_sessions_orders_by_last_active() {
        let s = Storage::open_in_memory().unwrap();
        let a = s.create_session("p", "m").unwrap();
        let b = s.create_session("p", "m").unwrap();
        s.touch_session(a, 200).unwrap();
        s.touch_session(b, 100).unwrap();
        let ids: Vec<i64> = s.list_sessions(1).unwrap().iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![a]);
    }
}
