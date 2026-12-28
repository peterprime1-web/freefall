//! The local record of tasks, in SQLite like the conversations.
use super::{
    model::{Memory, State, Step, Task},
    schedule::Schedule,
};
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub const INTERRUPTED: &str =
    "Primus closed while this task was running. It was not resumed; choose Retry if you still want it.";
pub const HELD: &str = "Primus restarted before this task ran. Start it when you are ready.";
pub const MISSED: &str = "Primus was closed when this was due. Start it when you are ready.";

/// How many tasks the Task Manager shows.
const SHOWN: i64 = 100;

const COLUMNS: &str =
    "id,description,created_at,updated_at,state,progress,note,steps,result,error,waiting,run_at,daily,memory";

pub struct Store {
    db: Connection,
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn task(row: &Row) -> rusqlite::Result<Task> {
    let state: String = row.get(4)?;
    let steps: String = row.get(7)?;
    let steps = serde_json::from_str::<Vec<serde_json::Value>>(&steps)
        .ok()
        .and_then(|list| list.iter().map(Step::from_json).collect::<Option<Vec<_>>>());
    let mut found = Task {
        id: row.get(0)?,
        description: row.get(1)?,
        created_at: row.get(2)?,
        updated_at: row.get(3)?,
        state: State::parse(&state).unwrap_or(State::Failed),
        progress: row.get::<_, i64>(5)?.clamp(0, 100) as u8,
        note: row.get(6)?,
        steps: Vec::new(),
        result: row.get(8)?,
        error: row.get(9)?,
        waiting: row.get(10)?,
        run_at: row.get(11)?,
        daily: row.get(12)?,
        memory: row
            .get::<_, Option<String>>(13)?
            .and_then(|m| serde_json::from_str(&m).ok())
            .map(|m| Memory::from_json(&m))
            .unwrap_or_default(),
    };
    match steps {
        Some(steps) => found.steps = steps,
        // A damaged plan is never guessed at.
        None => {
            if !found.state.is_final() {
                found.state = State::Failed;
                found.error = Some("The saved plan could not be read.".into());
            }
        }
    }
    Ok(found)
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        }
        let db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS tasks(
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                description TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('pending','running','completed','failed','cancelled')),
                progress INTEGER NOT NULL DEFAULT 0 CHECK(progress BETWEEN 0 AND 100),
                note TEXT NOT NULL DEFAULT '',
                steps TEXT NOT NULL DEFAULT '[]',
                result TEXT,
                error TEXT,
                waiting TEXT,
                hidden INTEGER NOT NULL DEFAULT 0);
            CREATE INDEX IF NOT EXISTS tasks_queue ON tasks(state,id);",
        )?;
        // Added after the first release of the table.
        for (column, kind) in [
            ("run_at", "INTEGER"),
            ("daily", "INTEGER NOT NULL DEFAULT 0"),
            ("memory", "TEXT"),
        ] {
            let there: bool = db.query_row(
                "SELECT COUNT(*)>0 FROM pragma_table_info('tasks') WHERE name=?1",
                [column],
                |r| r.get(0),
            )?;
            if !there {
                db.execute_batch(&format!("ALTER TABLE tasks ADD COLUMN {column} {kind}"))?;
            }
        }
        Ok(Self { db })
    }

    pub fn add(&self, description: &str, schedule: Schedule, steps: &[Step]) -> rusqlite::Result<Task> {
        let t = now();
        let steps: Vec<_> = steps.iter().map(Step::to_json).collect();
        self.db.execute(
            "INSERT INTO tasks(description,created_at,updated_at,state,run_at,daily,steps) VALUES(?1,?2,?2,'pending',?3,?4,?5)",
            params![
                description,
                t,
                schedule.run_at,
                schedule.daily,
                serde_json::Value::Array(steps).to_string()
            ],
        )?;
        let id = self.db.last_insert_rowid();
        self.get(id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    pub fn get(&self, id: i64) -> rusqlite::Result<Option<Task>> {
        self.db
            .query_row(&format!("SELECT {COLUMNS} FROM tasks WHERE id=?1"), [id], task)
            .optional()
    }

    /// The visible history, newest first.
    pub fn list(&self) -> rusqlite::Result<Vec<Task>> {
        let mut query = self.db.prepare(&format!(
            "SELECT {COLUMNS} FROM tasks WHERE hidden=0 ORDER BY id DESC LIMIT {SHOWN}"
        ))?;
        query.query_map([], task)?.collect()
    }

    /// The pending task whose turn it is: due, and not waiting for the user.
    pub fn next_ready(&self, now: i64) -> rusqlite::Result<Option<Task>> {
        self.db
            .query_row(
                &format!("SELECT {COLUMNS} FROM tasks WHERE state='pending' AND waiting IS NULL AND (run_at IS NULL OR run_at<=?1) ORDER BY COALESCE(run_at,created_at),id LIMIT 1"),
                [now],
                task,
            )
            .optional()
    }

    /// When the next scheduled task is due.
    pub fn next_due(&self) -> rusqlite::Result<Option<i64>> {
        self.db.query_row(
            "SELECT MIN(run_at) FROM tasks WHERE state='pending' AND waiting IS NULL",
            [],
            |r| r.get(0),
        )
    }

    pub fn save(&self, task: &Task) -> rusqlite::Result<()> {
        let steps: Vec<_> = task.steps.iter().map(Step::to_json).collect();
        self.db.execute(
            "UPDATE tasks SET updated_at=?2,state=?3,progress=?4,note=?5,steps=?6,result=?7,error=?8,waiting=?9,description=?10,memory=?11 WHERE id=?1",
            params![
                task.id,
                now(),
                task.state.name(),
                task.progress,
                task.note,
                serde_json::Value::Array(steps).to_string(),
                task.result,
                task.error,
                task.waiting,
                task.description,
                task.memory.to_json().to_string(),
            ],
        )?;
        Ok(())
    }

    /// Takes a finished task off the visible history.
    pub fn hide(&self, id: i64) -> rusqlite::Result<bool> {
        Ok(self.db.execute(
            "UPDATE tasks SET hidden=1 WHERE id=?1 AND state IN ('completed','failed','cancelled')",
            [id],
        )? == 1)
    }

    /// Run once at start. What was running is failed, never resumed; what was
    /// still waiting its turn is held until the user starts it.
    pub fn recover(&self) -> rusqlite::Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE tasks SET state='failed',error=?1,note='',waiting=NULL,updated_at=?2 WHERE state='running'",
            params![INTERRUPTED, now()],
        )?;
        // A schedule still to come stands; anything overdue is held.
        let t = now();
        tx.execute(
            "UPDATE tasks SET waiting=CASE WHEN run_at IS NULL THEN ?1 ELSE ?2 END,note='',updated_at=?3 WHERE state='pending' AND (run_at IS NULL OR run_at<=?3)",
            params![HELD, MISSED, t],
        )?;
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::{Manager, Tools};
    use std::sync::{Arc, atomic::AtomicBool};

    struct Never;
    impl Tools for Never {
        fn ask(&self, _: &str, _: bool, _: &Arc<AtomicBool>) -> Result<String, String> {
            Err("not asked".into())
        }
        fn open_app(&self, _: &str) -> Result<String, String> {
            Err("not opened".into())
        }
        fn save(&self, _: &str, _: &str) -> Result<String, String> {
            Err("not saved".into())
        }
        fn files(&self, _: &str, _: &Arc<AtomicBool>) -> Result<String, String> {
            Err("no files".into())
        }
        fn control(&self, _: &str, _: &Arc<AtomicBool>) -> Result<String, String> {
            Err("no control".into())
        }
    }

    #[test]
    fn a_damaged_plan_fails_and_does_not_block_the_queue() {
        let file = std::env::temp_dir().join(format!("primus-damaged-{}.sqlite3", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let manager = Manager::new(Store::open(&file).unwrap(), || {}).unwrap();
        let first = manager.create("bad").unwrap();
        let second = manager.create("good").unwrap();
        Store::open(&file)
            .unwrap()
            .db
            .execute("UPDATE tasks SET steps='nonsense' WHERE id=?1", [first.id])
            .unwrap();
        assert!(manager.run_next(&Never));
        assert!(manager.run_next(&Never));
        assert_eq!(manager.get(first.id).unwrap().state, State::Failed);
        assert_eq!(manager.get(second.id).unwrap().error.as_deref(), Some("not asked"));
        let _ = std::fs::remove_file(&file);
    }
}
