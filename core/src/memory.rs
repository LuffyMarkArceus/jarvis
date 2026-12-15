//! Memory system - episodic memory with SQLite

use crate::config::Config;
use crate::egress::Label;
use crate::error::{JarvisError, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// A mode setting's name as serde spells it ("allow_all").
fn name_of<T: Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
}

/// A conversation's stored settings: the model chosen on each tier (`None`:
/// the tier's default) and whether it is on the remote tier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationSettings {
    pub local: Option<String>,
    pub remote_model: Option<String>,
    pub remote: bool,
    /// `None`: stored before modes (6.6), so the configured default.
    pub mode: Option<crate::modes::Mode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_at: DateTime<Utc>,
    /// Where the content came from; `None` for messages stored before
    /// labels existed (see `Label::unknown`).
    #[serde(default)]
    pub label: Option<Label>,
    /// The model that wrote an answer; `None` for user messages, answers
    /// no model wrote, and messages stored before models were recorded.
    #[serde(default)]
    pub model: Option<String>,
}

/// The longest fact kept. A fact is a line, not a note, and each must fit
/// the prompt's facts block with room for others.
pub const MAX_FACT_CHARS: usize = 200;

/// Why `text` is too long to keep as a fact, if it is.
pub fn fact_too_long(text: &str) -> Option<String> {
    let n = text.trim().chars().count();
    (n > MAX_FACT_CHARS).then(|| {
        format!("a fact is at most {MAX_FACT_CHARS} characters (this one has {n}): keep the lasting part")
    })
}

/// A short, lasting fact about the owner, in the third person ("The owner
/// drives a grey Corolla"). Stored only on the owner's yes (Phase 8b).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    pub id: i64,
    pub text: String,
    /// The owner marked it as fine to send to a remote model.
    pub shareable: bool,
    /// The conversation it was proposed in, if any.
    pub source_session: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// A fact as it read at one moment: its number and when that text was
/// written. The number alone is not enough - a new fact can take a forgotten
/// one's - and an edit writes a new text. Sharing changes neither.
pub type FactVersion = (i64, i64);

impl Fact {
    pub fn version(&self) -> FactVersion {
        (self.id, self.updated_at.timestamp_micros())
    }
}

#[derive(Debug, Clone)]
pub struct MemoryManager {
    conn: Arc<Mutex<Connection>>,
    config: Config,
}

impl MemoryManager {
    pub fn new(config: Config) -> Result<Self> {
        std::fs::create_dir_all(&config.general.data_dir)
            .map_err(|e| JarvisError::Memory(format!("Failed to create data dir: {}", e)))?;

        let conn = Connection::open(&config.memory.db_path)
            .map_err(|e| JarvisError::Memory(format!("Failed to open db: {}", e)))?;

        let mgr = Self {
            conn: Arc::new(Mutex::new(conn)),
            config,
        };
        mgr.init_schema()?;
        Ok(mgr)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                title TEXT,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                updated_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                FOREIGN KEY(session_id) REFERENCES sessions(id)
            );
            CREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id);
            CREATE INDEX IF NOT EXISTS idx_messages_created ON messages(created_at);
            CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
                session_id UNINDEXED,
                role UNINDEXED,
                content,
                tokenize = 'porter unicode61'
            );
            CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
                INSERT INTO messages_fts(rowid, session_id, role, content)
                VALUES (new.id, new.session_id, new.role, new.content);
            END;

            ",
        )
        .map_err(|e| JarvisError::Memory(format!("Schema init failed: {}", e)))?;
        Self::add_label_column(&conn)?;
        Self::add_conversation_columns(&conn)?;
        Self::add_embeddings_table(&conn)?;
        Self::add_facts_table(&conn)?;
        Self::repair_fts_triggers(&conn)
    }

    /// Databases created before message labels lack the column. Adding it is
    /// idempotent: this runs on every start, against old and new files.
    fn add_label_column(conn: &Connection) -> Result<()> {
        let has: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('messages') WHERE name = 'label'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| JarvisError::Memory(format!("Schema check failed: {}", e)))?;
        if has == 0 {
            conn.execute("ALTER TABLE messages ADD COLUMN label TEXT", [])
                .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))?;
        }
        Ok(())
    }

    /// Phase 8a: one embedding per message, for recall by meaning. A trigger
    /// removes a message's embedding with it: this connection does not
    /// enable foreign keys, so `ON DELETE CASCADE` would do nothing.
    fn add_embeddings_table(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS message_embeddings (
                 message_id INTEGER PRIMARY KEY,
                 model TEXT NOT NULL,
                 dim INTEGER NOT NULL,
                 vector BLOB NOT NULL
             );
             CREATE TRIGGER IF NOT EXISTS message_embeddings_on_delete
             AFTER DELETE ON messages BEGIN
                 DELETE FROM message_embeddings WHERE message_id = old.id;
             END;",
        )
        .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))
    }

    /// Phase 8b: facts about the owner. Not tied to messages: deleting a
    /// conversation leaves the facts proposed in it.
    fn add_facts_table(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS facts (
                 id INTEGER PRIMARY KEY,
                 text TEXT NOT NULL,
                 shareable INTEGER NOT NULL DEFAULT 0,
                 source_session TEXT,
                 created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                 updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
             );",
        )
        .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))
    }

    /// Milestone 6.5a: each conversation's model and tier, each answer's
    /// model, and small settings ("last used"). Additive, and a no-op on a
    /// database that already has them.
    fn add_conversation_columns(conn: &Connection) -> Result<()> {
        let has = |table: &str, column: &str| -> Result<bool> {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
                params![column],
                |row| row.get::<_, i64>(0),
            )
            .map(|n| n > 0)
            .map_err(|e| JarvisError::Memory(format!("Schema check failed: {}", e)))
        };
        let migrate = |sql: &str| {
            conn.execute(sql, [])
                .map(|_| ())
                .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))
        };
        if !has("sessions", "model")? {
            migrate("ALTER TABLE sessions ADD COLUMN model TEXT")?;
        }
        if !has("sessions", "remote")? {
            migrate("ALTER TABLE sessions ADD COLUMN remote INTEGER NOT NULL DEFAULT 0")?;
        }
        if !has("messages", "model")? {
            migrate("ALTER TABLE messages ADD COLUMN model TEXT")?;
        }
        migrate("CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
        // 6.5b: a model choice per tier. 6.5a kept only the active tier's
        // model in `model`; once, when the column arrives, a conversation on
        // remote moves it to `remote_model`, and the last-used setting
        // splits the same way. After that `model` is always the local one.
        if !has("sessions", "remote_model")? {
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 ALTER TABLE sessions ADD COLUMN remote_model TEXT;
                 UPDATE sessions SET remote_model = model, model = NULL WHERE remote = 1;
                 INSERT OR IGNORE INTO settings (key, value)
                     SELECT CASE WHEN COALESCE((SELECT value FROM settings WHERE key = 'last_remote'), '0') = '1'
                                 THEN 'last_remote_model' ELSE 'last_local_model' END, value
                     FROM settings WHERE key = 'last_model';
                 DELETE FROM settings WHERE key IN ('last_model', 'last_remote');
                 COMMIT;",
            )
            .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))?;
        }
        // 6.6: a conversation's mode; NULL until it is saved with one.
        for (column, kind) in [
            ("autonomy", "TEXT"),
            ("approval", "TEXT"),
            ("sandbox", "INTEGER"),
        ] {
            if !has("sessions", column)? {
                migrate(&format!("ALTER TABLE sessions ADD COLUMN {column} {kind}"))?;
            }
        }
        Ok(())
    }

    /// The delete and update triggers keep the search index in step with
    /// `messages`. They once used FTS5's 'delete' command, which only an
    /// external-content table accepts - ours stores its own copy - so every
    /// delete or update of a message failed. Recreated on every start, which
    /// also repairs databases made with the old ones.
    fn repair_fts_triggers(conn: &Connection) -> Result<()> {
        // Only once, and atomically: a message deleted between a DROP and
        // its CREATE would leave its text searchable.
        let repaired: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'trigger'
                 AND name IN ('messages_ad', 'messages_au')
                 AND sql LIKE '%WHERE rowid = old.id%'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))?;
        if repaired == 2 {
            return Ok(());
        }
        conn.execute_batch(
            "BEGIN IMMEDIATE;
             DROP TRIGGER IF EXISTS messages_ad;
             DROP TRIGGER IF EXISTS messages_au;
             CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                 DELETE FROM messages_fts WHERE rowid = old.id;
             END;
             CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
                 DELETE FROM messages_fts WHERE rowid = old.id;
                 INSERT INTO messages_fts(rowid, session_id, role, content)
                 VALUES (new.id, new.session_id, new.role, new.content);
             END;
             COMMIT;",
        )
        .map_err(|e| JarvisError::Memory(format!("Migration failed: {}", e)))
    }

    /// A conversation's chosen models and tier; `None` if there is no such
    /// conversation.
    pub fn session_settings(&self, session_id: &str) -> Result<Option<ConversationSettings>> {
        let conn = self.conn.lock().unwrap();
        let row = conn.query_row(
            "SELECT model, remote_model, remote, autonomy, approval, sandbox FROM sessions WHERE id = ?1",
            params![session_id],
            |row| {
                let autonomy: Option<String> = row.get(3)?;
                let approval: Option<String> = row.get(4)?;
                let sandbox: Option<i64> = row.get(5)?;
                let autonomy = autonomy
                    .and_then(|t| serde_json::from_value(serde_json::Value::String(t)).ok());
                let approval = approval
                    .and_then(|t| serde_json::from_value(serde_json::Value::String(t)).ok());
                let mode = match (autonomy, approval, sandbox) {
                    (Some(autonomy), Some(approval), Some(sandbox)) => Some(crate::modes::Mode {
                        autonomy,
                        approval,
                        sandbox: sandbox != 0,
                    }),
                    _ => None,
                };
                Ok(ConversationSettings {
                    local: row.get(0)?,
                    remote_model: row.get(1)?,
                    remote: row.get::<_, i64>(2)? != 0,
                    mode,
                })
            },
        );
        match row {
            Ok(found) => Ok(Some(found)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(JarvisError::Memory(format!("Query failed: {}", e))),
        }
    }

    pub fn save_session_settings(
        &self,
        session_id: &str,
        settings: &ConversationSettings,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET model = ?2, remote_model = ?3, remote = ?4,
                 autonomy = ?5, approval = ?6, sandbox = ?7 WHERE id = ?1",
            params![
                session_id,
                settings.local,
                settings.remote_model,
                settings.remote as i64,
                settings.mode.map(|m| name_of(&m.autonomy)),
                settings.mode.map(|m| name_of(&m.approval)),
                settings.mode.map(|m| m.sandbox as i64),
            ],
        )
        .map(|_| ())
        .map_err(|e| JarvisError::Memory(format!("Failed to save session settings: {}", e)))
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |row| row.get(0),
        ) {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(JarvisError::Memory(format!("Query failed: {}", e))),
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map(|_| ())
        .map_err(|e| JarvisError::Memory(format!("Failed to save setting: {}", e)))
    }

    /// An answer, with the model that wrote it - in the same insert, so an
    /// answer never exists without its model.
    pub fn add_answer(
        &self,
        session_id: &str,
        content: &str,
        label: Option<&Label>,
        model: Option<&str>,
    ) -> Result<i64> {
        self.insert_message(session_id, "assistant", content, label, model)
    }

    pub fn create_session(&self, session_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, title) VALUES (?1, ?2)",
            params![session_id, "New Session"],
        )
        .map_err(|e| JarvisError::Memory(format!("Failed to create session: {}", e)))?;
        Ok(())
    }

    /// Does this session still exist?
    ///
    /// Used when resuming the saved active session: the file outlives a
    /// `session delete`, so its id alone is not proof the conversation is
    /// still there.
    pub fn session_exists(&self, session_id: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT 1 FROM sessions WHERE id = ?1")
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        stmt.exists(params![session_id])
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))
    }

    pub fn add_message(&self, session_id: &str, role: &str, content: &str) -> Result<i64> {
        self.add_labeled_message(session_id, role, content, None)
    }

    /// Store a message with where its content came from, so a later turn
    /// (or recall from another session) can still tell.
    pub fn add_labeled_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        label: Option<&Label>,
    ) -> Result<i64> {
        self.insert_message(session_id, role, content, label, None)
    }

    fn insert_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        label: Option<&Label>,
        model: Option<&str>,
    ) -> Result<i64> {
        self.create_session(session_id)?;
        let label = label.and_then(|l| serde_json::to_string(l).ok());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO messages (session_id, role, content, label, model) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![session_id, role, content, label, model],
        )
        .map_err(|e| JarvisError::Memory(format!("Failed to add message: {}", e)))?;

        // Update session timestamp
        let _ = conn.execute(
            "UPDATE sessions SET updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
            params![session_id],
        );

        Ok(conn.last_insert_rowid())
    }

    pub fn get_recent_messages(&self, session_id: &str, limit: usize) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, role, content, created_at, label, model
                 FROM messages 
                 WHERE session_id = ?1 
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?2",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;

        let rows = stmt
            .query_map(params![session_id, limit as i64], |row| {
                let created_at_str: String = row.get(4)?;
                let created_at = parse_timestamp(&created_at_str);
                Ok(Message {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    created_at,
                    label: parse_label(row.get(5)?),
                    model: row.get(6)?,
                })
            })
            .map_err(|e| JarvisError::Memory(format!("Query map failed: {}", e)))?;

        let mut messages = Vec::new();
        for msg in rows {
            messages.push(msg.map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))?);
        }
        // The query selects newest-first so LIMIT keeps the latest messages;
        // flip back to chronological order for callers.
        messages.reverse();
        Ok(messages)
    }
}

impl MemoryManager {
    pub fn list_sessions(&self, limit: usize) -> Result<Vec<SessionInfo>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT s.id, s.title, s.created_at, s.updated_at, COUNT(m.id) as msg_count
                 FROM sessions s
                 LEFT JOIN messages m ON m.session_id = s.id
                 GROUP BY s.id
                 ORDER BY s.updated_at DESC
                 LIMIT ?1",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;

        let rows = stmt
            .query_map(params![limit as i64], |row| {
                let created_at_str: String = row.get(2)?;
                let updated_at_str: String = row.get(3)?;
                let created_at = parse_timestamp(&created_at_str);
                let updated_at = parse_timestamp(&updated_at_str);
                Ok(SessionInfo {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    created_at,
                    updated_at,
                    message_count: row.get(4)?,
                })
            })
            .map_err(|e| JarvisError::Memory(format!("Query map failed: {}", e)))?;

        let mut sessions = Vec::new();
        for s in rows {
            sessions.push(s.map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))?);
        }
        Ok(sessions)
    }

    /// A conversation's title; `None` if it has none or does not exist.
    pub fn session_title(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        match conn.query_row(
            "SELECT title FROM sessions WHERE id = ?1",
            params![session_id],
            |row| row.get::<_, Option<String>>(0),
        ) {
            Ok(title) => Ok(title),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(JarvisError::Memory(format!("Query failed: {}", e))),
        }
    }

    pub fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE sessions SET title = ?1 WHERE id = ?2",
            params![title, session_id],
        )
        .map_err(|e| JarvisError::Memory(format!("Failed to update title: {}", e)))?;
        Ok(())
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(|e| JarvisError::Memory(format!("Failed to delete messages: {}", e)))?;
        conn.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
            .map_err(|e| JarvisError::Memory(format!("Failed to delete session: {}", e)))?;
        Ok(())
    }

    /// Store a fact the owner said yes to. Returns its number.
    pub fn add_fact(
        &self,
        text: &str,
        shareable: bool,
        source_session: Option<&str>,
    ) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        let now = fact_time();
        conn.execute(
            "INSERT INTO facts (text, shareable, source_session, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![text, shareable, source_session, now],
        )
        .map_err(|e| JarvisError::Memory(format!("Failed to store fact: {}", e)))?;
        Ok(conn.last_insert_rowid())
    }

    /// Every fact, the most recently stored or replaced first.
    pub fn facts(&self) -> Result<Vec<Fact>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, text, shareable, source_session, updated_at FROM facts
                 ORDER BY updated_at DESC, id DESC",
            )
            .map_err(|e| JarvisError::Memory(format!("Failed to read facts: {}", e)))?;
        let rows = stmt
            .query_map([], |row| {
                Ok(Fact {
                    id: row.get(0)?,
                    text: row.get(1)?,
                    shareable: row.get(2)?,
                    source_session: row.get(3)?,
                    updated_at: parse_timestamp(&row.get::<_, String>(4)?),
                })
            })
            .map_err(|e| JarvisError::Memory(format!("Failed to read facts: {}", e)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| JarvisError::Memory(format!("Failed to read facts: {}", e)))
    }

    /// Replace fact `id`'s text, keeping its number. It becomes the newest.
    pub fn replace_fact(&self, id: i64, text: &str, shareable: bool) -> Result<()> {
        self.change_fact(
            id,
            "UPDATE facts SET text = ?2, shareable = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, text, shareable, fact_time()],
        )
    }

    pub fn forget_fact(&self, id: i64) -> Result<()> {
        self.change_fact(id, "DELETE FROM facts WHERE id = ?1", params![id])
    }

    /// Mark fact `id` as fine (or not) to send to a remote model. Its age is
    /// unchanged: sharing is not a new fact.
    pub fn set_fact_shareable(&self, id: i64, shareable: bool) -> Result<()> {
        self.change_fact(
            id,
            "UPDATE facts SET shareable = ?2 WHERE id = ?1",
            params![id, shareable],
        )
    }

    /// Run a statement on one fact; a number with no fact is an error the
    /// owner can read, not a silent no-op.
    fn change_fact(&self, id: i64, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn
            .execute(sql, args)
            .map_err(|e| JarvisError::Memory(format!("Failed to change fact {id}: {}", e)))?;
        if changed == 0 {
            return Err(JarvisError::Memory(format!("there is no fact {id}")));
        }
        Ok(())
    }

    pub fn get_all_messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, role, content, created_at, label, model
                 FROM messages 
                 WHERE session_id = ?1 
                 ORDER BY created_at ASC, id ASC",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;

        let rows = stmt
            .query_map(params![session_id], |row| {
                let created_at_str: String = row.get(4)?;
                let created_at = parse_timestamp(&created_at_str);
                Ok(Message {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    role: row.get(2)?,
                    content: row.get(3)?,
                    created_at,
                    label: parse_label(row.get(5)?),
                    model: row.get(6)?,
                })
            })
            .map_err(|e| JarvisError::Memory(format!("Query map failed: {}", e)))?;

        let mut messages = Vec::new();
        for msg in rows {
            messages.push(msg.map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))?);
        }
        Ok(messages)
    }

    /// Delete conversations with no messages, except those in `keep`.
    pub fn prune_empty_sessions(&self, keep: &[String]) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT s.id FROM sessions s LEFT JOIN messages m ON m.session_id = s.id GROUP BY s.id HAVING COUNT(m.id) = 0",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;

        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;

        let mut to_delete: Vec<String> = Vec::new();
        for r in rows.flatten() {
            if !keep.contains(&r) {
                to_delete.push(r);
            }
        }
        let count = to_delete.len();
        for id in to_delete {
            let _ = conn.execute("DELETE FROM sessions WHERE id = ?1", params![id]);
        }
        Ok(count)
    }

    /// Backfill FTS for messages that exist but aren't indexed.
    pub fn backfill_fts(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.session_id, m.role, m.content FROM messages m
                 LEFT JOIN messages_fts f ON f.rowid = m.id
                 WHERE f.rowid IS NULL",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let mut items = Vec::new();
        for r in rows {
            items.push(r.map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))?);
        }
        let count = items.len();
        for (id, session_id, role, content) in items {
            let _ = conn.execute(
                "INSERT INTO messages_fts(rowid, session_id, role, content) VALUES (?1, ?2, ?3, ?4)",
                params![id, session_id, role, content],
            );
        }
        Ok(count)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallResult {
    pub session_id: String,
    pub message_id: i64,
    pub role: String,
    pub content: String,
    pub snippet: String,
    pub rank: f64,
    pub created_at: DateTime<Utc>,
    pub label: Option<Label>,
}

/// Words that carry no retrieval signal on their own.
///
/// FTS5 cannot know that "the" or "what" is noise, and an OR-query containing
/// them matches nearly every message, which pushes the useful result out of
/// the top `limit`.
const RECALL_STOPWORDS: &[&str] = &[
    "a", "about", "an", "and", "any", "are", "as", "at", "be", "been", "but", "by", "can", "could",
    "did", "do", "does", "for", "from", "get", "had", "has", "have", "how", "i", "if", "in",
    "into", "is", "it", "its", "just", "me", "my", "of", "on", "or", "our", "please", "should",
    "so", "some", "tell", "than", "that", "the", "their", "them", "then", "there", "these", "they",
    "this", "to", "was", "we", "were", "what", "when", "where", "which", "who", "why", "will",
    "with", "would", "you", "your",
];

/// Whether `word` (lowercase) says nothing on its own.
pub(crate) fn is_stopword(word: &str) -> bool {
    RECALL_STOPWORDS.contains(&word)
}

/// Self-admissions that an answer was not sourced.
///
/// Remembering these teaches the model its own past failure: the string "as of
/// my knowledge cutoff, 1.54.0" was a wrong answer, and injecting it into a
/// later turn makes the next answer more likely to repeat it. Our own
/// grounding notes are included for the same reason.
const UNRELIABLE_MARKERS: &[&str] = &[
    "does not appear in the sources i read",
    "do not appear in the sources i read",
    "could not retrieve a source",
    "as of my knowledge cutoff",
];

/// The most terms one recall query may use.
const MAX_RECALL_TERMS: usize = 8;

/// The terms a recall query should match on.
///
/// A natural question is not an FTS5 query: punctuation is syntax there, and
/// stopwords dominate the match. The request is reduced to significant words,
/// each quoted so a word like `OR` cannot become an operator.
pub fn recall_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    // Hyphens and underscores stay inside a term: `rust-analyzer` and `ICE-9`
    // are single subjects, not two. FTS5 tokenises the quoted phrase itself.
    for raw in query.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_') {
        let term = raw.trim_matches(|c: char| c == '-' || c == '_');
        let length = term.chars().count();
        // Short numbers still carry meaning in a version or an error code.
        let significant = length >= 3 || (length >= 2 && term.chars().all(|c| c.is_ascii_digit()));
        if !significant {
            continue;
        }
        let lower = term.to_lowercase();
        if RECALL_STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if !terms.iter().any(|seen| seen.to_lowercase() == lower) {
            terms.push(term.to_string());
        }
        // A pasted document has hundreds of terms. The expression only needs
        // enough to find related material, and FTS ranking degrades when every
        // word is OR-ed together.
        if terms.len() == MAX_RECALL_TERMS {
            break;
        }
    }
    terms
}

/// An FTS5 expression that matches any significant term.
fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Comparable form of a message: lowercase, alphanumeric words only.
///
/// Used for duplicate detection and for recognising the current request in
/// recall results. Punctuation carries no meaning for either job, and treating
/// `France?` and `France` as different would let duplicates through.
pub fn normalize_content(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() || c == '-' || c == '_' {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Is this recalled message the current request itself?
///
/// Asking the same question again is the most common repeat in real use, and
/// the FTS match for it is the question from older sessions. Handing that back
/// as "memory" tells the model nothing and spends prompt budget, so it is
/// dropped. Only an identical request is dropped: a stored answer to it is
/// still context.
pub fn is_echo(result: &RecallResult, input: &str) -> bool {
    if result.role != "user" {
        return false;
    }
    normalize_content(&result.content) == normalize_content(input)
}

/// Answers that said they had no source are not worth remembering.
fn is_unreliable(result: &RecallResult) -> bool {
    if result.role != "assistant" {
        return false;
    }
    let lower = result.content.to_lowercase();
    UNRELIABLE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Render recalled messages as a bounded block for the prompt.
///
/// Returns `None` when there is nothing worth adding. The block is labelled
/// as earlier material so the model does not read it as the current request.
pub fn render_recall(results: &[RecallResult], max_chars: usize) -> Option<String> {
    if results.is_empty() || max_chars == 0 {
        return None;
    }
    let mut block = String::from(
        "Earlier exchanges from previous sessions, for context only (not part of the current request):\n",
    );
    for result in results {
        let content = result
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let content = truncate_chars(&content, 240);
        let line = format!(
            "- {} ({}): {}\n",
            format_relative_time(&result.created_at),
            result.role,
            content
        );
        if block.len() + line.len() > max_chars {
            break;
        }
        block.push_str(&line);
    }
    if block.lines().count() <= 1 {
        return None;
    }
    Some(block)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max.saturating_sub(3)).collect();
    format!("{}...", cut.trim_end())
}

impl MemoryManager {
    pub fn stats(&self) -> Result<MemoryStats> {
        let conn = self.conn.lock().unwrap();
        let total_messages: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap_or(0);
        let total_sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap_or(0);
        drop(conn);
        let db_size_bytes = std::fs::metadata(&self.config.memory.db_path)
            .map(|m| m.len())
            .unwrap_or(0);
        Ok(MemoryStats {
            total_messages,
            total_sessions,
            db_size_bytes,
        })
    }

    /// Recall relevant messages across all sessions using FTS5.
    /// Store `vector` as `message_id`'s embedding under `model`, replacing
    /// any earlier one.
    pub fn store_embedding(&self, message_id: i64, model: &str, vector: &[f32]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        // Only while the message exists: it may have been deleted while the
        // embedding was being made, and its vector must not outlive it.
        conn.execute(
            "INSERT OR REPLACE INTO message_embeddings (message_id, model, dim, vector)
             SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM messages WHERE id = ?1)",
            params![
                message_id,
                model,
                vector.len() as i64,
                crate::embed::to_blob(vector)
            ],
        )
        .map_err(|e| JarvisError::Memory(format!("Failed to store embedding: {}", e)))?;
        Ok(())
    }

    /// Messages recall could return that have no embedding for `model`:
    /// user and assistant messages with content, oldest first.
    pub fn pending_embeddings(&self, model: &str, limit: usize) -> Result<Vec<(i64, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.content FROM messages m
                 LEFT JOIN message_embeddings e ON e.message_id = m.id AND e.model = ?1
                 WHERE e.message_id IS NULL
                   AND m.role IN ('user', 'assistant')
                   AND TRIM(m.content) != ''
                 ORDER BY m.id
                 LIMIT ?2",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let rows = stmt
            .query_map(params![model, limit as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))
    }

    /// Every `model` embedding, except those of `exclude_session`'s messages.
    pub fn embeddings_except(
        &self,
        model: &str,
        exclude_session: Option<&str>,
    ) -> Result<Vec<(i64, Vec<f32>)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT e.message_id, e.vector FROM message_embeddings e
                 JOIN messages m ON m.id = e.message_id
                 WHERE e.model = ?1 AND (?2 IS NULL OR m.session_id != ?2)
                 ORDER BY e.message_id",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let rows = stmt
            .query_map(params![model, exclude_session], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let mut out = Vec::new();
        for row in rows {
            let (id, blob) = row.map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))?;
            if let Some(vector) = crate::embed::from_blob(&blob) {
                out.push((id, vector));
            }
        }
        Ok(out)
    }

    /// (messages embedded under `model`, messages recall could return).
    pub fn embedding_counts(&self, model: &str) -> Result<(usize, usize)> {
        let conn = self.conn.lock().unwrap();
        let count = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<usize> {
            conn.query_row(sql, p, |row| row.get::<_, i64>(0))
                .map(|n| n as usize)
                .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))
        };
        let embedded = count(
            "SELECT COUNT(*) FROM message_embeddings e JOIN messages m ON m.id = e.message_id
             WHERE e.model = ?1",
            &[&model],
        )?;
        let total = count(
            "SELECT COUNT(*) FROM messages
             WHERE role IN ('user', 'assistant') AND TRIM(content) != ''",
            &[],
        )?;
        Ok((embedded, total))
    }

    /// The messages `ids` as recall results, in that order; ids that no
    /// longer exist are skipped.
    pub fn recall_results_by_ids(&self, ids: &[i64]) -> Result<Vec<RecallResult>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT session_id, role, content, id, 0.0, content, created_at, label
                 FROM messages WHERE id = ?1",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let mut out = Vec::new();
        for id in ids {
            match stmt.query_row(params![id], row_to_recall) {
                Ok(result) => out.push(result),
                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                Err(e) => return Err(JarvisError::Memory(format!("Query failed: {}", e))),
            }
        }
        Ok(out)
    }

    pub fn recall(&self, query: &str, limit: usize) -> Result<Vec<RecallResult>> {
        self.recall_in(query, limit, None)
    }

    /// Recall from every session except `exclude_session`.
    ///
    /// The current session is excluded when recall feeds a turn, because its
    /// recent messages are already in the prompt; repeating them spends the
    /// budget on text the model has just read.
    pub fn recall_in(
        &self,
        query: &str,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> Result<Vec<RecallResult>> {
        let limit = limit.max(1);
        let terms = recall_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.conn.lock().unwrap();
        // Over-fetch: deduplication and the unreliable-answer filter both drop
        // rows, and the caller asked for `limit` useful ones.
        let fetch = (limit * 4).max(limit) as i64;
        let expression = fts_query(&terms);

        let sql = "SELECT f.session_id, f.role, f.content, f.rowid, f.rank,
                          snippet(messages_fts, 2, '', '', ' ... ', 40) as snip,
                          m.created_at, m.label
                   FROM messages_fts f
                   JOIN messages m ON m.id = f.rowid
                   WHERE messages_fts MATCH ?1
                     AND (?2 IS NULL OR f.session_id != ?2)
                   ORDER BY f.rank
                   LIMIT ?3";

        // A prepare or step failure (corrupt index, unknown function) falls
        // back to substring search. The statement is collected inside the
        // match because the row iterator borrows it.
        let mut results: Vec<RecallResult> = Vec::new();
        let outcome = match conn.prepare(sql) {
            Ok(mut stmt) => {
                let rows =
                    stmt.query_map(params![expression, exclude_session, fetch], row_to_recall);
                match rows {
                    Ok(rows) => {
                        let mut failed = false;
                        for row in rows {
                            match row {
                                Ok(result) => results.push(result),
                                Err(_) => {
                                    failed = true;
                                    break;
                                }
                            }
                        }
                        if failed {
                            Err(())
                        } else {
                            Ok(())
                        }
                    }
                    Err(_) => Err(()),
                }
            }
            Err(_) => Err(()),
        };
        if outcome.is_err() {
            return self.like_fallback(&conn, &terms, limit as i64, exclude_session);
        }

        Ok(self.curate(results, limit, exclude_session))
    }

    /// Substring search used only when FTS cannot run (a corrupt or missing
    /// index). It matches the first significant term, not the whole question,
    /// which would almost never appear verbatim.
    fn like_fallback(
        &self,
        conn: &Connection,
        terms: &[String],
        limit: i64,
        exclude_session: Option<&str>,
    ) -> Result<Vec<RecallResult>> {
        let term = terms.first().cloned().unwrap_or_default();
        let mut stmt = conn
            .prepare(
                "SELECT session_id, role, content, id, 0.0 as rank, content, created_at, label
                 FROM messages
                 WHERE content LIKE '%' || ?1 || '%'
                   AND (?2 IS NULL OR session_id != ?2)
                 ORDER BY created_at DESC
                 LIMIT ?3",
            )
            .map_err(|e| JarvisError::Memory(format!("Query failed: {}", e)))?;
        let rows = stmt
            .query_map(params![term, exclude_session, limit], row_to_recall)
            .map_err(|e| JarvisError::Memory(format!("Query map failed: {}", e)))?;
        let mut results = Vec::new();
        for row in rows {
            results.push(row.map_err(|e| JarvisError::Memory(format!("Row error: {}", e)))?);
        }
        Ok(self.curate(results, limit as usize, exclude_session))
    }

    /// Drop duplicates, unreliable answers and the current session, preserving
    /// FTS ranking, then cap to `limit`.
    pub(crate) fn curate(
        &self,
        results: Vec<RecallResult>,
        limit: usize,
        exclude_session: Option<&str>,
    ) -> Vec<RecallResult> {
        let mut seen: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for result in results {
            if result.role != "user" && result.role != "assistant" {
                continue;
            }
            if exclude_session.is_some_and(|id| result.session_id == id) {
                continue;
            }
            if is_unreliable(&result) {
                continue;
            }
            let key = normalize_content(&result.content);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(result);
            if out.len() == limit {
                break;
            }
        }
        out
    }
}

fn row_to_recall(row: &rusqlite::Row<'_>) -> rusqlite::Result<RecallResult> {
    let created_at: String = row.get(6)?;
    Ok(RecallResult {
        session_id: row.get(0)?,
        role: row.get(1)?,
        content: row.get(2)?,
        message_id: row.get(3)?,
        rank: row.get(4)?,
        snippet: row.get(5)?,
        created_at: parse_timestamp(&created_at),
        label: parse_label(row.get(7)?),
    })
}

/// A stored label. Unreadable JSON is treated as no label, which the egress
/// check handles as unknown - never as allowed.
fn parse_label(raw: Option<String>) -> Option<Label> {
    raw.and_then(|r| serde_json::from_str(&r).ok())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryStats {
    pub total_messages: i64,
    pub total_sessions: i64,
    pub db_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub message_count: i64,
}

/// Parse a stored timestamp.
///
/// SQLite's `CURRENT_TIMESTAMP` writes `YYYY-MM-DD HH:MM:SS` in UTC, which is
/// not RFC3339. Accepting both formats keeps relative ages honest: a memory
/// from last month must not read as "just now".
/// A fact's timestamp: sub-second, so a fact stored or replaced a moment
/// after another still sorts as newer.
fn fact_time() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn parse_timestamp(text: &str) -> DateTime<Utc> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return parsed.with_timezone(&Utc);
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return naive.and_utc();
        }
    }
    Utc::now()
}

pub fn format_relative_time(dt: &DateTime<Utc>) -> String {
    let now = Utc::now();
    let diff = now.signed_duration_since(*dt);
    if diff.num_seconds() < 60 {
        "just now".to_string()
    } else if diff.num_minutes() < 60 {
        format!("{}m ago", diff.num_minutes())
    } else if diff.num_hours() < 24 {
        format!("{}h ago", diff.num_hours())
    } else if diff.num_days() < 7 {
        format!("{}d ago", diff.num_days())
    } else {
        dt.format("%Y-%m-%d").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn recall_result(role: &str, content: &str) -> RecallResult {
        RecallResult {
            session_id: "s1".to_string(),
            message_id: 1,
            role: role.to_string(),
            content: content.to_string(),
            snippet: content.to_string(),
            rank: 1.0,
            created_at: Utc::now(),
            label: None,
        }
    }

    // ---------------------------------------------------------------- terms

    #[test]
    fn recall_terms_drop_question_words_and_short_words() {
        assert_eq!(
            recall_terms("what is the latest version of the rust programming language"),
            vec!["latest", "version", "rust", "programming", "language"]
        );
    }

    #[test]
    fn recall_terms_split_on_punctuation_but_keep_identifiers() {
        // A raw question is not a valid FTS5 expression: "?" and "," would be
        // syntax. Hyphenated identifiers stay whole.
        assert_eq!(
            recall_terms("did I fix the ICE-9 bug, or not?"),
            vec!["fix", "ICE-9", "bug", "not"]
        );
        assert_eq!(
            recall_terms("upgrade rust-analyzer to 1.99"),
            vec!["upgrade", "rust-analyzer", "99"]
        );
    }

    #[test]
    fn a_two_digit_number_survives_but_a_two_letter_word_does_not() {
        assert_eq!(recall_terms("error 42"), vec!["error", "42"]);
        assert_eq!(recall_terms("go to it"), Vec::<String>::new());
    }

    #[test]
    fn recall_terms_deduplicate_ignoring_case() {
        assert_eq!(recall_terms("Rust rust RUST"), vec!["Rust"]);
    }

    #[test]
    fn a_long_paste_is_bounded_to_a_few_terms() {
        let paste = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
        let terms = recall_terms(paste);
        assert_eq!(terms.len(), MAX_RECALL_TERMS);
        assert_eq!(terms[0], "alpha");
    }

    #[test]
    fn a_request_of_only_stopwords_has_no_terms() {
        assert!(recall_terms("what is it").is_empty());
        assert!(recall_terms("   ").is_empty());
    }

    #[test]
    fn the_fts_expression_quotes_every_term() {
        let terms = vec!["rust".to_string(), "OR".to_string(), "version".to_string()];
        assert_eq!(fts_query(&terms), "\"rust\" OR \"OR\" OR \"version\"");
    }

    #[test]
    fn a_quote_in_a_term_cannot_escape_the_quoting() {
        let terms = vec!["ru\"st".to_string()];
        assert_eq!(fts_query(&terms), "\"rust\"");
    }

    // ------------------------------------------------------------ filtering

    #[test]
    fn an_unsourced_assistant_answer_is_not_recalled() {
        let result = recall_result("assistant", "As of my knowledge cutoff, Rust is 1.54.0.");
        assert!(is_unreliable(&result));
    }

    #[test]
    fn our_own_grounding_note_marks_an_answer_unreliable() {
        let result = recall_result(
            "assistant",
            "It is 1.64.\n\nNote: 1.64 does not appear in the sources I read, so treat it with caution.",
        );
        assert!(is_unreliable(&result));
    }

    #[test]
    fn a_user_message_is_never_filtered_as_unreliable() {
        let result = recall_result("user", "you said as of my knowledge cutoff last time");
        assert!(!is_unreliable(&result));
    }

    #[test]
    fn a_repeated_question_is_an_echo_not_memory() {
        let result = recall_result("user", "What is the capital of France?");
        assert!(is_echo(&result, "what is the capital of france"));
        assert!(is_echo(&result, "  What is the capital of France?  "));
    }

    #[test]
    fn a_question_that_merely_shares_words_is_not_an_echo() {
        let result = recall_result("user", "what is the capital of france");
        assert!(!is_echo(&result, "what is the capital of germany"));
    }

    #[test]
    fn a_stored_answer_to_the_same_question_is_still_context() {
        let result = recall_result("assistant", "The capital of France is Paris.");
        assert!(!is_echo(&result, "what is the capital of france"));
    }

    #[test]
    fn a_sourced_answer_is_worth_recalling() {
        let result = recall_result("assistant", "The latest stable version of Rust is 1.99.1.");
        assert!(!is_unreliable(&result));
    }

    // -------------------------------------------------------------- render

    #[test]
    fn rendering_labels_the_block_as_earlier_context() {
        let block = render_recall(&[recall_result("user", "my name is Shrey")], 600)
            .expect("a non-empty block");
        assert!(block.contains("previous sessions"));
        assert!(block.contains("user"));
        assert!(block.contains("my name is Shrey"));
        assert!(block.contains("not part of the current request"));
    }

    #[test]
    fn rendering_nothing_is_none() {
        assert!(render_recall(&[], 600).is_none());
    }

    #[test]
    fn rendering_respects_the_character_budget() {
        let results: Vec<RecallResult> = (0..5)
            .map(|i| recall_result("user", &format!("{}{}", "x".repeat(200), i)))
            .collect();
        let block = render_recall(&results, 320).expect("a non-empty block");
        assert!(block.len() <= 320, "block was {} chars", block.len());
        // One over-long line would blow the budget, so the whole entry is
        // dropped rather than half-written.
        assert!(block.lines().count() > 1);
    }

    #[test]
    fn rendering_truncates_an_over_long_message() {
        let long = "a".repeat(500);
        let block = render_recall(&[recall_result("user", &long)], 1000).expect("a block");
        assert!(block.contains("..."));
    }

    // ------------------------------------------------------------ timestamps

    #[test]
    fn a_sqlite_timestamp_is_parsed_not_replaced_with_now() {
        // CURRENT_TIMESTAMP format, not RFC3339.
        let parsed = parse_timestamp("2020-01-02 03:04:05");
        assert_eq!(
            parsed.format("%Y-%m-%d %H:%M:%S").to_string(),
            "2020-01-02 03:04:05"
        );
    }

    #[test]
    fn an_rfc3339_timestamp_is_also_accepted() {
        let parsed = parse_timestamp("2020-01-02T03:04:05Z");
        assert_eq!(parsed.format("%Y-%m-%d").to_string(), "2020-01-02");
    }

    // ------------------------------------------------------------- database

    fn temp_manager() -> (MemoryManager, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("jarvis-memory-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut config = Config::default();
        config.general.data_dir = dir.clone();
        config.memory.db_path = dir.join("memory.db");
        let manager = MemoryManager::new(config).expect("manager");
        (manager, dir)
    }

    // ------------------------------------------------------------ embeddings

    #[test]
    fn the_embeddings_table_migrates_twice() {
        let (manager, dir) = temp_manager();
        let config = manager.config.clone();
        drop(manager);
        let again = MemoryManager::new(config).expect("second start migrates nothing");
        let tables: i64 = again
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('message_embeddings', 'message_embeddings_on_delete')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2, "the table and its trigger");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_embedding_is_stored_and_read_back() {
        let (manager, dir) = temp_manager();
        manager.create_session("a").unwrap();
        let id = manager
            .add_message("a", "user", "I bought a Corolla")
            .unwrap();
        manager.store_embedding(id, "m", &[0.5, -1.0]).unwrap();
        assert_eq!(
            manager.embeddings_except("m", None).unwrap(),
            vec![(id, vec![0.5, -1.0])]
        );
        assert_eq!(manager.embedding_counts("m").unwrap(), (1, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn another_models_vectors_are_not_returned() {
        // Review Focus: a changed embedding_model never compares across models.
        let (manager, dir) = temp_manager();
        manager.create_session("a").unwrap();
        let id = manager.add_message("a", "user", "hello there").unwrap();
        manager.store_embedding(id, "a-model", &[1.0, 0.0]).unwrap();
        assert!(manager
            .embeddings_except("b-model", None)
            .unwrap()
            .is_empty());
        assert_eq!(
            manager.pending_embeddings("b-model", 10).unwrap(),
            vec![(id, "hello there".to_string())]
        );
        assert!(manager
            .pending_embeddings("a-model", 10)
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deleting_a_conversation_deletes_its_embeddings() {
        // Review Focus: a deleted conversation is never recalled by meaning.
        let (manager, dir) = temp_manager();
        manager.create_session("gone").unwrap();
        manager.create_session("kept").unwrap();
        let gone = manager.add_message("gone", "user", "secret plan").unwrap();
        let kept = manager
            .add_message("kept", "user", "ordinary note")
            .unwrap();
        manager.store_embedding(gone, "m", &[1.0]).unwrap();
        manager.store_embedding(kept, "m", &[1.0]).unwrap();
        manager.delete_session("gone").unwrap();
        let ids: Vec<i64> = manager
            .embeddings_except("m", None)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, vec![kept]);
        assert_eq!(manager.embedding_counts("m").unwrap(), (1, 1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_embedding_for_a_message_deleted_meanwhile_is_not_stored() {
        // Final review, Important: the worker reads a message, waits on the
        // model, and the conversation is deleted before the vector returns.
        let (manager, dir) = temp_manager();
        manager.create_session("gone").unwrap();
        let id = manager.add_message("gone", "user", "secret plan").unwrap();
        manager.delete_session("gone").unwrap();
        manager.store_embedding(id, "m", &[1.0, 0.0]).unwrap();
        let rows: i64 = manager
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM message_embeddings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rows, 0,
            "an orphan vector of deleted content stayed on disk"
        );
        assert_eq!(manager.embedding_counts("m").unwrap(), (0, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pending_skips_system_rows_and_blank_messages() {
        let (manager, dir) = temp_manager();
        manager.create_session("a").unwrap();
        manager.add_message("a", "system", "a system note").unwrap();
        manager.add_message("a", "user", "   ").unwrap();
        let answer = manager.add_message("a", "assistant", "an answer").unwrap();
        let pending: Vec<i64> = manager
            .pending_embeddings("m", 10)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(pending, vec![answer]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_results_come_back_in_the_order_asked() {
        let (manager, dir) = temp_manager();
        manager.create_session("a").unwrap();
        let first = manager.add_message("a", "user", "first").unwrap();
        let second = manager.add_message("a", "assistant", "second").unwrap();
        let found = manager.recall_results_by_ids(&[second, first]).unwrap();
        let ids: Vec<i64> = found.iter().map(|r| r.message_id).collect();
        assert_eq!(ids, vec![second, first]);
        assert_eq!(found[0].content, "second");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_label_is_stored_and_read_back_with_its_message() {
        let (manager, dir) = temp_manager();
        let mut label = Label::of(crate::egress::Origin::File);
        label.paths.insert("/home/u/notes.txt".into());
        manager
            .add_labeled_message("s", "assistant", "Contents of notes: milk", Some(&label))
            .unwrap();
        manager.add_message("s", "user", "and the milk?").unwrap();
        let history = manager.get_recent_messages("s", 10).unwrap();
        assert_eq!(history[0].label.as_ref(), Some(&label));
        assert_eq!(history[1].label, None);
        let recalled = manager.recall("milk", 5).unwrap();
        assert!(recalled.iter().any(|r| r.label.as_ref() == Some(&label)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_database_from_before_labels_is_migrated_once() {
        let dir = std::env::temp_dir().join(format!("jarvis-migrate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("memory.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
                 role TEXT NOT NULL, content TEXT NOT NULL, created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO messages (session_id, role, content) VALUES ('s', 'assistant', 'old');",
            )
            .unwrap();
        }
        let mut config = Config::default();
        config.general.data_dir = dir.clone();
        config.memory.db_path = db;
        // Twice: the second start must find the column and do nothing.
        for _ in 0..2 {
            let manager = MemoryManager::new(config.clone()).expect("migrated");
            let old = manager.get_recent_messages("s", 10).unwrap();
            assert_eq!(
                (old[0].content.as_str(), old[0].label.clone()),
                ("old", None)
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_finds_a_message_from_another_session() {
        let (manager, dir) = temp_manager();
        manager.create_session("old").unwrap();
        manager
            .add_message("old", "user", "my project lives in /mnt/storage/CS/jarvis")
            .unwrap();

        let found = manager
            .recall_in("where does my project live", 5, Some("current"))
            .unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].content.contains("/mnt/storage/CS/jarvis"));

        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_excludes_the_current_session() {
        let (manager, dir) = temp_manager();
        manager.create_session("current").unwrap();
        manager
            .add_message("current", "user", "the deployment password is hunter2")
            .unwrap();

        // Only the current session has this text, so excluding it must leave
        // nothing - the recent window already carries those messages.
        let found = manager
            .recall_in("deployment password", 5, Some("current"))
            .unwrap();
        assert!(found.is_empty());

        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_deduplicates_identical_messages() {
        let (manager, dir) = temp_manager();
        manager.create_session("a").unwrap();
        manager.create_session("b").unwrap();
        for session in ["a", "b"] {
            manager
                .add_message(
                    session,
                    "user",
                    "remember the staging host is db-staging.internal",
                )
                .unwrap();
        }

        let found = manager.recall_in("staging host", 5, None).unwrap();
        assert_eq!(found.len(), 1, "identical text appeared twice");

        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_skips_an_unsourced_answer_but_keeps_the_question() {
        let (manager, dir) = temp_manager();
        manager.create_session("old").unwrap();
        manager
            .add_message("old", "user", "what version of rust is current")
            .unwrap();
        manager
            .add_message(
                "old",
                "assistant",
                "As of my knowledge cutoff, the current rust version is 1.54.0.",
            )
            .unwrap();

        let found = manager.recall_in("current rust version", 5, None).unwrap();
        assert!(found.iter().any(|r| r.role == "user"));
        assert!(
            !found.iter().any(|r| r.role == "assistant"),
            "a self-admitted-unsourced answer was recalled"
        );

        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_finds_a_multi_word_question_by_any_term() {
        let (manager, dir) = temp_manager();
        manager.create_session("old").unwrap();
        manager
            .add_message("old", "user", "the ceremony is in Reykjavik this year")
            .unwrap();

        // Natural questions are OR-of-terms, so an unrelated word does not
        // make the whole query miss.
        let found = manager
            .recall_in("when is the ceremony happening", 5, None)
            .unwrap();
        assert_eq!(found.len(), 1);

        drop(manager);
        let _ = std::fs::remove_dir_all(dir);
    }

    // Real use, found 2026-11-18: the delete and update triggers used FTS5's
    // 'delete' command, which only external-content tables accept, so
    // deleting a conversation with messages always failed ("SQL logic
    // error"), and so did any update of a message.

    fn fts_test_config() -> (Config, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("jarvis-fts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = Config::default();
        config.general.data_dir = dir.clone();
        config.memory.db_path = dir.join("memory.db");
        (config, dir)
    }

    #[test]
    fn deleting_a_conversation_with_messages_works_and_leaves_search() {
        let (config, dir) = fts_test_config();
        let memory = MemoryManager::new(config).unwrap();
        memory
            .add_message("a", "user", "remember the kumquat")
            .unwrap();
        memory
            .add_message("b", "user", "a kumquat elsewhere")
            .unwrap();
        memory.delete_session("a").unwrap();
        let found: Vec<String> = memory
            .recall("kumquat", 10)
            .unwrap()
            .into_iter()
            .map(|r| r.session_id)
            .collect();
        assert_eq!(found, vec!["b".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn updating_a_message_keeps_search_in_step() {
        let (config, dir) = fts_test_config();
        let memory = MemoryManager::new(config).unwrap();
        let id = memory
            .add_message("a", "user", "the old word persimmon")
            .unwrap();
        {
            let conn = memory.conn.lock().unwrap();
            conn.execute(
                "UPDATE messages SET content = 'the new word lychee' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        }
        assert!(memory.recall("persimmon", 10).unwrap().is_empty());
        assert_eq!(memory.recall("lychee", 10).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_database_with_the_old_triggers_is_repaired() {
        let (config, dir) = fts_test_config();
        {
            let memory = MemoryManager::new(config.clone()).unwrap();
            let conn = memory.conn.lock().unwrap();
            conn.execute_batch(
                "DROP TRIGGER messages_ad;
                 CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
                     INSERT INTO messages_fts(messages_fts, rowid, session_id, role, content)
                     VALUES('delete', old.id, old.session_id, old.role, old.content);
                 END;",
            )
            .unwrap();
        }
        let memory = MemoryManager::new(config).unwrap();
        memory.add_message("a", "user", "hello").unwrap();
        memory.delete_session("a").unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    // ----------------------------------------------------------------- facts

    #[test]
    fn facts_migrate_twice() {
        let (manager, dir) = temp_manager();
        manager
            .add_fact("The owner drives a grey Corolla", false, None)
            .unwrap();
        let config = manager.config.clone();
        drop(manager);
        let again = MemoryManager::new(config).expect("second start migrates nothing");
        assert_eq!(again.facts().unwrap().len(), 1, "facts survive a restart");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fact_is_stored_and_listed_newest_first() {
        let (manager, dir) = temp_manager();
        let car = manager
            .add_fact("The owner drives a grey Corolla", false, Some("s1"))
            .unwrap();
        let cat = manager
            .add_fact("The owner has a cat called Miso", true, None)
            .unwrap();
        let facts = manager.facts().unwrap();
        assert_eq!(facts.iter().map(|f| f.id).collect::<Vec<_>>(), [cat, car]);
        assert_eq!(facts[0].text, "The owner has a cat called Miso");
        assert!(facts[0].shareable);
        assert_eq!(facts[0].source_session, None);
        assert!(!facts[1].shareable);
        assert_eq!(facts[1].source_session.as_deref(), Some("s1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn replacing_a_fact_keeps_its_number() {
        let (manager, dir) = temp_manager();
        let cat = manager
            .add_fact("The owner has one cat", false, None)
            .unwrap();
        let car = manager
            .add_fact("The owner drives a grey Corolla", false, None)
            .unwrap();
        manager
            .replace_fact(cat, "The owner has two cats", true)
            .unwrap();
        let facts = manager.facts().unwrap();
        assert_eq!(facts.len(), 2);
        // The replacement is the newest fact, under its old number.
        assert_eq!(facts[0].id, cat);
        assert_eq!(facts[0].text, "The owner has two cats");
        assert!(facts[0].shareable);
        assert_eq!(facts[1].id, car);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn forgetting_or_replacing_a_missing_fact_is_a_clear_error() {
        let (manager, dir) = temp_manager();
        manager
            .add_fact("The owner has one cat", false, None)
            .unwrap();
        let before = manager.facts().unwrap();
        for result in [
            manager.forget_fact(7),
            manager.replace_fact(7, "The owner has two cats", false),
            manager.set_fact_shareable(7, true),
        ] {
            let error = result.expect_err("there is no fact 7").to_string();
            assert!(error.contains("there is no fact 7"), "{error}");
        }
        let after = manager.facts().unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after[0].text, before[0].text);
        assert_eq!(after[0].shareable, before[0].shareable);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sharing_is_toggled() {
        let (manager, dir) = temp_manager();
        let id = manager
            .add_fact("The owner has one cat", false, None)
            .unwrap();
        manager.set_fact_shareable(id, true).unwrap();
        assert!(manager.facts().unwrap()[0].shareable);
        manager.set_fact_shareable(id, false).unwrap();
        assert!(!manager.facts().unwrap()[0].shareable);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deleting_a_conversation_leaves_its_facts() {
        // A fact belongs to the owner, not to the conversation it came from.
        let (manager, dir) = temp_manager();
        manager.create_session("s1").unwrap();
        manager
            .add_message("s1", "user", "I drive a grey Corolla")
            .unwrap();
        manager
            .add_fact("The owner drives a grey Corolla", false, Some("s1"))
            .unwrap();
        manager.delete_session("s1").unwrap();
        assert_eq!(manager.facts().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
