use super::*;
use crate::tasks::store::{HELD, INTERRUPTED};
use std::path::PathBuf;

type Hook = Box<dyn Fn(&Manager) + Send>;

/// Replies in order; runs `during` in the middle of a call.
#[derive(Default)]
struct Fake {
    replies: Mutex<Vec<Result<String, String>>>,
    asked: Mutex<Vec<(String, bool)>>,
    opened: Mutex<Vec<String>>,
    saved: Mutex<Vec<(String, String)>>,
    during: Mutex<Option<(Arc<Manager>, Hook)>>,
}

impl Tools for Fake {
    fn ask(&self, prompt: &str, search: bool, _: &Arc<AtomicBool>) -> Result<String, String> {
        lock(&self.asked).push((prompt.into(), search));
        if let Some((manager, hook)) = lock(&self.during).take() {
            hook(&manager);
        }
        let mut replies = lock(&self.replies);
        if replies.is_empty() {
            return Err("no reply left".into());
        }
        replies.remove(0)
    }
    fn open_app(&self, name: &str) -> Result<String, String> {
        lock(&self.opened).push(name.into());
        Ok(format!("Opened {name}."))
    }
    fn save(&self, name: &str, content: &str) -> Result<String, String> {
        lock(&self.saved).push((name.into(), content.into()));
        Ok(format!("Saved {name}."))
    }
    fn files(&self, request: &str, _: &Arc<AtomicBool>) -> Result<String, String> {
        lock(&self.opened).push(format!("files: {request}"));
        Ok("Found two files.".into())
    }
    fn control(&self, instruction: &str, _: &Arc<AtomicBool>) -> Result<String, String> {
        lock(&self.opened).push(instruction.into());
        Ok("Typed it.".into())
    }
}

fn fake(replies: &[Result<&str, &str>]) -> Fake {
    let replies = replies
        .iter()
        .map(|r| r.map(String::from).map_err(String::from))
        .collect();
    Fake {
        replies: Mutex::new(replies),
        ..Default::default()
    }
}

fn manager() -> Arc<Manager> {
    Arc::new(Manager::new(Store::open(":memory:").unwrap(), || {}).unwrap())
}

const ONE_STEP: &str = r#"{"steps":[{"action":"think","detail":"write it"}]}"#;

struct Database(PathBuf);

impl Database {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("primus-tasks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
    fn open(&self) -> Manager {
        Manager::new(Store::open(self.0.join("tasks.sqlite3")).unwrap(), || {}).unwrap()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_task_is_planned_then_carried_out_with_progress() {
    let changes = Arc::new(Mutex::new(Vec::new()));
    let manager = Arc::new(Manager::new(Store::open(":memory:").unwrap(), || {}).unwrap());
    let task = manager.create("  Compare two phones and save it  ").unwrap();
    assert_eq!(task.state, State::Pending);
    assert_eq!(task.description, "Compare two phones and save it");
    assert!(task.created_at > 0);
    let tools = fake(&[
        Ok(
            r#"{"steps":[{"action":"search","detail":"specs"},{"action":"think","detail":"compare"},{"action":"save","detail":"phones.md"}]}"#,
        ),
        Ok("the specs"),
        Ok("the comparison"),
    ]);
    let seen = changes.clone();
    let id = task.id;
    *lock(&tools.during) = Some((manager.clone(), Box::new(move |m| lock(&seen).push(m.get(id).unwrap()))));
    assert!(manager.run_next(&tools));
    assert!(!manager.run_next(&tools));
    let planning = lock(&changes)[0].clone();
    assert_eq!((planning.state, planning.progress), (State::Running, 5));
    let done = manager.get(id).unwrap();
    assert_eq!((done.state, done.progress), (State::Completed, 100));
    assert_eq!(done.result.as_deref(), Some("the comparison\n\nSaved phones.md."));
    assert!(lock(&tools.asked)[1].1, "the search step searches");
    assert!(lock(&tools.asked)[2].0.contains("the specs"));
    assert_eq!(lock(&tools.saved)[0].1, "the comparison");
    assert_eq!(manager.take_finished()[0].state, State::Completed);
    assert!(manager.take_finished().is_empty());
}

#[test]
fn several_tasks_wait_and_run_oldest_first() {
    let manager = manager();
    let first = manager.create("first").unwrap();
    let second = manager.create("second").unwrap();
    assert_ne!(first.id, second.id);
    let tools = fake(&[Ok(ONE_STEP), Ok("one"), Ok(ONE_STEP), Ok("two")]);
    assert!(manager.run_next(&tools));
    assert_eq!(manager.get(second.id).unwrap().state, State::Pending);
    assert!(manager.run_next(&tools));
    assert_eq!(manager.get(first.id).unwrap().result.as_deref(), Some("one"));
    assert_eq!(manager.get(second.id).unwrap().result.as_deref(), Some("two"));
    assert_eq!(manager.list().unwrap()[0].id, second.id);
}

#[test]
fn failures_are_recorded_and_can_be_retried() {
    let manager = manager();
    let task = manager.create("do it").unwrap();
    manager.run_next(&fake(&[Err("Gemini took too long.")]));
    let failed = manager.get(task.id).unwrap();
    assert_eq!(failed.state, State::Failed);
    assert_eq!(failed.error.as_deref(), Some("Gemini took too long."));
    let again = manager.retry(task.id).unwrap();
    assert_eq!(again.description, "do it");
    // A badly formed plan is asked for once more.
    manager.run_next(&fake(&[Ok("nonsense"), Ok(ONE_STEP), Ok("done")]));
    assert_eq!(manager.get(again.id).unwrap().state, State::Completed);
    assert!(manager.retry(again.id).is_err());
    let no = manager.create("email Bob").unwrap();
    let tools = fake(&[Ok(r#"{"unsupported":"Cannot send email."}"#)]);
    manager.run_next(&tools);
    assert!(
        manager
            .get(no.id)
            .unwrap()
            .error
            .unwrap()
            .contains("Cannot send email.")
    );
    assert_eq!(lock(&tools.asked).len(), 1);
}

#[test]
fn a_tool_that_panics_fails_only_its_task() {
    let manager = manager();
    let task = manager.create("boom").unwrap();
    let tools = fake(&[Ok(ONE_STEP)]);
    *lock(&tools.during) = Some((manager.clone(), Box::new(|_| panic!("tool broke"))));
    assert!(manager.run_next(&tools));
    assert_eq!(manager.get(task.id).unwrap().state, State::Failed);
}

#[test]
fn a_pending_or_running_task_can_be_cancelled() {
    let manager = manager();
    let running = manager.create("long").unwrap();
    let waiting = manager.create("later").unwrap();
    manager.cancel(waiting.id).unwrap();
    let tools = fake(&[Ok(ONE_STEP), Ok("too late")]);
    let id = running.id;
    *lock(&tools.during) = Some((manager.clone(), Box::new(move |m| m.cancel(id).unwrap())));
    assert!(manager.run_next(&tools));
    let cancelled = manager.get(id).unwrap();
    assert_eq!(cancelled.state, State::Cancelled);
    assert_eq!((cancelled.result, cancelled.error), (None, None));
    assert_eq!(lock(&tools.asked).len(), 1, "no step ran after the cancel");
    assert!(manager.cancel(id).is_err());
    assert!(!manager.run_next(&tools));
}

#[test]
fn opening_an_app_waits_for_approval() {
    let manager = manager();
    let task = manager.create("open the calculator").unwrap();
    let tools = fake(&[Ok(r#"{"steps":[{"action":"open","detail":"Calculator"}]}"#)]);
    manager.run_next(&tools);
    let held = manager.get(task.id).unwrap();
    assert_eq!(held.state, State::Pending);
    assert!(held.waiting.unwrap().contains("Calculator"));
    assert!(lock(&tools.opened).is_empty());
    assert!(!manager.run_next(&tools));
    manager.allow(task.id).unwrap();
    assert!(manager.run_next(&tools));
    assert_eq!(*lock(&tools.opened), ["Calculator"]);
    assert_eq!(manager.get(task.id).unwrap().state, State::Completed);
    assert!(manager.allow(task.id).is_err());
}

#[test]
fn history_survives_a_restart_and_nothing_resumes_by_itself() {
    let database = Database::new("restart");
    let (done, cut_off, queued);
    {
        let manager = database.open();
        done = manager.create("done").unwrap().id;
        manager.run_next(&fake(&[Ok(ONE_STEP), Ok("kept")]));
        cut_off = manager.create("cut off").unwrap().id;
        manager.update(cut_off, |t| t.become_(State::Running)).unwrap();
        queued = manager.create("queued").unwrap().id;
    }
    let manager = database.open();
    assert_eq!(manager.get(done).unwrap().result.as_deref(), Some("kept"));
    let interrupted = manager.get(cut_off).unwrap();
    assert_eq!(interrupted.state, State::Failed);
    assert_eq!(interrupted.error.as_deref(), Some(INTERRUPTED));
    assert_eq!(manager.get(queued).unwrap().waiting.as_deref(), Some(HELD));
    let tools = fake(&[Ok(ONE_STEP), Ok("now")]);
    assert!(!manager.run_next(&tools));
    manager.allow(queued).unwrap();
    assert!(manager.run_next(&tools));
    assert_eq!(manager.get(queued).unwrap().state, State::Completed);
}

#[test]
fn an_approval_does_not_outlive_a_restart() {
    let database = Database::new("approval");
    let plan = r#"{"steps":[{"action":"open","detail":"Calculator"}]}"#;
    let id;
    {
        let manager = database.open();
        id = manager.create("open it").unwrap().id;
        manager.run_next(&fake(&[Ok(plan)]));
        manager.allow(id).unwrap();
    }
    let manager = database.open();
    let tools = fake(&[]);
    assert!(!manager.run_next(&tools));
    // Starting it again still asks before opening.
    manager.allow(id).unwrap();
    manager.run_next(&tools);
    assert!(lock(&tools.opened).is_empty());
    assert!(manager.get(id).unwrap().waiting.unwrap().contains("Calculator"));
}

#[test]
fn closing_marks_the_running_task_interrupted() {
    let manager = manager();
    let task = manager.create("long").unwrap();
    let next = manager.create("next").unwrap();
    let tools = fake(&[Ok(ONE_STEP)]);
    *lock(&tools.during) = Some((manager.clone(), Box::new(|m| m.shutdown())));
    manager.run_next(&tools);
    let stopped = manager.get(task.id).unwrap();
    assert_eq!(stopped.state, State::Failed);
    assert_eq!(stopped.error.as_deref(), Some(INTERRUPTED));
    assert!(!manager.run_next(&tools));
    assert_eq!(manager.get(next.id).unwrap().state, State::Pending);
}

#[test]
fn only_finished_tasks_leave_the_visible_history() {
    let manager = manager();
    let task = manager.create("keep me").unwrap();
    assert!(manager.remove(task.id).is_err());
    manager.cancel(task.id).unwrap();
    manager.remove(task.id).unwrap();
    assert!(manager.list().unwrap().is_empty());
    assert_eq!(manager.get(task.id).unwrap().state, State::Cancelled);
    assert!(manager.create("   ").is_err());
    assert!(manager.create(&"x".repeat(2_001)).is_err());
    assert!(manager.create("new").unwrap().id > task.id);
}

#[test]
fn the_worker_thread_runs_what_is_created() {
    let manager = manager();
    manager.start(fake(&[Ok(ONE_STEP), Ok("in the background")])).unwrap();
    let id = manager.create("go").unwrap().id;
    for _ in 0..500 {
        if manager.get(id).unwrap().state.is_final() {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(manager.get(id).unwrap().state, State::Completed);
    manager.shutdown();
}

#[test]
fn a_follow_up_step_adds_to_the_plan() {
    let manager = manager();
    let task = manager.create("dig in").unwrap();
    let tools = fake(&[
        Ok(r#"{"steps":[{"action":"search","detail":"topic"},{"action":"more","detail":"gaps"}]}"#),
        Ok("first findings"),
        Ok(r#"{"steps":[{"action":"think","detail":"write up"}]}"#),
        Ok("final answer"),
    ]);
    manager.run_next(&tools);
    let done = manager.get(task.id).unwrap();
    assert_eq!(done.steps.len(), 3);
    assert_eq!(done.result.as_deref(), Some("final answer"));
}

#[test]
fn files_run_and_app_control_waits_for_approval() {
    let manager = manager();
    let task = manager.create("note my files").unwrap();
    let tools = fake(&[Ok(
        r#"{"steps":[{"action":"files","detail":"list pdfs"},{"action":"control","detail":"In Notepad type the list"}]}"#,
    )]);
    manager.run_next(&tools);
    assert_eq!(*lock(&tools.opened), ["files: list pdfs"]);
    assert!(manager.get(task.id).unwrap().waiting.unwrap().contains("Notepad"));
    assert_eq!(manager.take_finished()[0].state, State::Pending);
    manager.allow(task.id).unwrap();
    manager.run_next(&tools);
    assert!(lock(&tools.opened)[1].contains("Found two files."));
    assert_eq!(manager.get(task.id).unwrap().state, State::Completed);
}

#[test]
fn a_reminder_waits_for_its_time_and_repeats_daily() {
    let manager = manager();
    let later = Schedule {
        run_at: Some(now() + DAY),
        daily: false,
    };
    let future = manager.schedule("Remind me to rest", later).unwrap();
    let tools = fake(&[]);
    assert!(!manager.run_next(&tools), "not due yet");
    let past = Schedule {
        run_at: Some(now() - 1_000),
        daily: true,
    };
    let due = manager.schedule("Remind me to stretch", past).unwrap();
    assert!(manager.run_next(&tools));
    assert_eq!(
        manager.get(due.id).unwrap().result.as_deref(),
        Some("Remind me to stretch")
    );
    assert!(lock(&tools.asked).is_empty(), "no model call for a reminder");
    let list = manager.list().unwrap();
    assert_eq!(list.len(), 3);
    assert!(list[0].daily && list[0].run_at.unwrap() > now());
    assert_eq!(list[0].state, State::Pending);
    manager.cancel(list[0].id).unwrap();
    assert_eq!(manager.list().unwrap().len(), 3, "cancelling ends the series");
    assert_eq!(manager.get(future.id).unwrap().state, State::Pending);
}

#[test]
fn a_restart_keeps_future_schedules_and_holds_missed_ones() {
    let database = Database::new("schedules");
    let (ahead, missed);
    {
        let manager = database.open();
        let at = |t| Schedule {
            run_at: Some(t),
            daily: false,
        };
        ahead = manager.schedule("Remind me later", at(now() + DAY)).unwrap().id;
        missed = manager.schedule("Remind me earlier", at(now() - DAY)).unwrap().id;
    }
    let manager = database.open();
    assert_eq!(manager.get(ahead).unwrap().waiting, None);
    assert_eq!(
        manager.get(missed).unwrap().waiting.as_deref(),
        Some(crate::tasks::store::MISSED)
    );
    assert!(!manager.run_next(&fake(&[])));
}

#[test]
fn a_table_from_the_first_release_gains_the_new_columns() {
    let database = Database::new("migrate");
    std::fs::create_dir_all(&database.0).unwrap();
    let db = rusqlite::Connection::open(database.0.join("tasks.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TABLE tasks(id INTEGER PRIMARY KEY AUTOINCREMENT, description TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, state TEXT NOT NULL, progress INTEGER NOT NULL DEFAULT 0, note TEXT NOT NULL DEFAULT '', steps TEXT NOT NULL DEFAULT '[]', result TEXT, error TEXT, waiting TEXT, hidden INTEGER NOT NULL DEFAULT 0);
         INSERT INTO tasks(description,created_at,updated_at,state,result) VALUES('old',1,1,'completed','kept');",
    )
    .unwrap();
    drop(db);
    let manager = database.open();
    assert_eq!(manager.list().unwrap()[0].result.as_deref(), Some("kept"));
    manager.create("new").unwrap();
}
