//! Provider independent, versioned local conversation store.
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: String,
    pub content: String,
    pub created_at: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
}
pub struct Store {
    db: Connection,
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
fn tick(db: &Connection) -> rusqlite::Result<i64> {
    let latest: i64 = db.query_row("SELECT COALESCE(MAX(updated_at),0) FROM conversations", [], |r| {
        r.get(0)
    })?;
    Ok(now().max(latest.saturating_add(1)))
}
impl Store {
    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        }
        let db = Connection::open(path)?;
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS schema_version(version INTEGER NOT NULL);
            INSERT INTO schema_version SELECT 1 WHERE NOT EXISTS(SELECT 1 FROM schema_version);
            CREATE TABLE IF NOT EXISTS conversations(id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS messages(id INTEGER PRIMARY KEY AUTOINCREMENT, conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE, role TEXT NOT NULL CHECK(role IN ('user','assistant')), content TEXT NOT NULL, created_at INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS messages_order ON messages(conversation_id,id);
            CREATE INDEX IF NOT EXISTS conversations_updated ON conversations(updated_at DESC);
            CREATE VIRTUAL TABLE IF NOT EXISTS conversation_search USING fts5(conversation_id UNINDEXED, text, tokenize='unicode61');
            CREATE TRIGGER IF NOT EXISTS message_search_add AFTER INSERT ON messages BEGIN INSERT INTO conversation_search(conversation_id,text) VALUES(new.conversation_id,new.content); END;
            CREATE TRIGGER IF NOT EXISTS message_search_delete AFTER DELETE ON messages BEGIN DELETE FROM conversation_search WHERE conversation_id=old.conversation_id AND text=old.content; END;")?;
        Ok(Self { db })
    }
    pub fn create(&self) -> rusqlite::Result<Conversation> {
        let t = tick(&self.db)?;
        let id = format!("{t}-{}-{}", std::process::id(), NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let title = "New conversation".to_string();
        self.db
            .execute("INSERT INTO conversations VALUES(?1,?2,?3,?3)", params![id, title, t])?;
        Ok(Conversation {
            id,
            title,
            created_at: t,
            updated_at: t,
        })
    }
    pub fn save_message(&self, id: &str, role: &str, content: &str) -> rusqlite::Result<()> {
        if role != "user" && role != "assistant" {
            return Err(rusqlite::Error::InvalidParameterName(role.into()));
        }
        let tx = self.db.unchecked_transaction()?;
        let t = tick(&tx)?;
        tx.execute(
            "INSERT INTO messages(conversation_id,role,content,created_at) VALUES(?1,?2,?3,?4)",
            params![id, role, content, t],
        )?;
        tx.execute("UPDATE conversations SET updated_at=?2 WHERE id=?1", params![id, t])?;
        if role == "user" {
            let title: String = tx.query_row("SELECT title FROM conversations WHERE id=?1", [id], |r| r.get(0))?;
            if title == "New conversation" {
                let short = content
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(64)
                    .collect::<String>();
                tx.execute("UPDATE conversations SET title=?2 WHERE id=?1", params![id, short])?;
            }
        }
        tx.commit()
    }
    pub fn messages(&self, id: &str) -> rusqlite::Result<Vec<Message>> {
        let mut q = self
            .db
            .prepare("SELECT role,content,created_at FROM messages WHERE conversation_id=?1 ORDER BY id")?;
        q.query_map([id], |r| {
            Ok(Message {
                role: r.get(0)?,
                content: r.get(1)?,
                created_at: r.get(2)?,
            })
        })?
        .collect()
    }
    pub fn list(&self) -> rusqlite::Result<Vec<Conversation>> {
        let mut q = self
            .db
            .prepare("SELECT id,title,created_at,updated_at FROM conversations ORDER BY updated_at DESC,id DESC")?;
        q.query_map([], |r| {
            Ok(Conversation {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
                updated_at: r.get(3)?,
            })
        })?
        .collect()
    }
    pub fn rename(&self, id: &str, title: &str) -> rusqlite::Result<()> {
        let t = tick(&self.db)?;
        self.db.execute(
            "UPDATE conversations SET title=?2,updated_at=?3 WHERE id=?1",
            params![id, title.trim(), t],
        )?;
        Ok(())
    }
    pub fn delete(&self, id: &str) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM conversations WHERE id=?1", [id])?;
        Ok(())
    }
    pub fn search(&self, term: &str) -> rusqlite::Result<Vec<Conversation>> {
        let needle = term
            .split_whitespace()
            .map(|x| format!("\"{}\"", x.replace('"', "")))
            .collect::<Vec<_>>()
            .join(" AND ");
        if needle.is_empty() {
            return self.list();
        }
        let mut q=self.db.prepare("SELECT DISTINCT c.id,c.title,c.created_at,c.updated_at FROM conversations c LEFT JOIN conversation_search f ON f.conversation_id=c.id WHERE c.title LIKE ?1 OR f.rowid IN (SELECT rowid FROM conversation_search WHERE text MATCH ?2) ORDER BY c.updated_at DESC")?;
        q.query_map(params![format!("%{term}%"), needle], |r| {
            Ok(Conversation {
                id: r.get(0)?,
                title: r.get(1)?,
                created_at: r.get(2)?,
                updated_at: r.get(3)?,
            })
        })?
        .collect()
    }
    pub fn exists(&self, id: &str) -> rusqlite::Result<bool> {
        self.db
            .query_row("SELECT 1 FROM conversations WHERE id=?1", [id], |r| r.get::<_, i32>(0))
            .optional()
            .map(|x| x.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn store() -> Store {
        Store::open(":memory:").unwrap()
    }
    #[test]
    fn database_creation_and_crud() {
        let d = store();
        let c = d.create().unwrap();
        d.save_message(&c.id, "user", "Explain tides").unwrap();
        assert_eq!(d.messages(&c.id).unwrap()[0].content, "Explain tides");
        assert_eq!(d.list().unwrap()[0].title, "Explain tides");
        d.rename(&c.id, "Ocean tides").unwrap();
        assert_eq!(d.list().unwrap()[0].title, "Ocean tides");
        d.delete(&c.id).unwrap();
        assert!(d.list().unwrap().is_empty());
    }
    #[test]
    fn search_finds_title_and_message_text() {
        let d = store();
        let c = d.create().unwrap();
        d.save_message(&c.id, "user", "Tell me about Saturn rings").unwrap();
        assert_eq!(d.search("Saturn").unwrap().len(), 1);
        assert_eq!(d.search("Tell").unwrap().len(), 1);
    }
    #[test]
    fn history_order_and_interrupted_generation_keep_user_turn() {
        let d = store();
        let a = d.create().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = d.create().unwrap();
        d.save_message(&a.id, "user", "saved before provider request").unwrap();
        let list = d.list().unwrap();
        assert_eq!(list[0].id, a.id);
        assert_eq!(list[1].id, b.id);
        let history = d.messages(&a.id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "user");
        assert!(d.messages(&b.id).unwrap().is_empty());
    }
}
