//! The task queue: one task at a time, oldest first, on its own thread.
use super::{
    model::{Action, State, Step, Task},
    planner,
    store::Store,
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

const MAX_DESCRIPTION: usize = 2_000;

/// What carries steps out. `stop` turns true when the call should be given up.
pub trait Tools: Send {
    /// One model reply. Implementations also give up after a time limit.
    fn ask(&self, prompt: &str, search: bool, stop: &Arc<AtomicBool>) -> Result<String, String>;
    fn open_app(&self, name: &str) -> Result<String, String>;
    /// Saves a new file, never replacing one, and says where.
    fn save(&self, name: &str, content: &str) -> Result<String, String>;
}

/// A task that has just finished, for telling the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finished {
    pub id: i64,
    pub state: State,
    pub description: String,
}

type Running = Option<(i64, Arc<AtomicBool>)>;

pub struct Manager {
    store: Mutex<Store>,
    /// Locked before `store` wherever both are held.
    running: Mutex<Running>,
    /// Steps the user allowed. Never saved: a restart asks again.
    allowed: Mutex<HashSet<(i64, usize)>>,
    finished: Mutex<Vec<Finished>>,
    work: (Mutex<bool>, Condvar),
    closing: AtomicBool,
    changed: Box<dyn Fn() + Send + Sync>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn database(e: rusqlite::Error) -> String {
    format!("The task list could not be saved: {e}")
}

impl Manager {
    /// Recovers what an earlier run left behind. `changed` is called after
    /// every change, from whichever thread made it.
    pub fn new(store: Store, changed: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        store.recover().map_err(database)?;
        Ok(Self {
            store: Mutex::new(store),
            running: Mutex::new(None),
            allowed: Mutex::default(),
            finished: Mutex::default(),
            work: (Mutex::new(false), Condvar::new()),
            closing: AtomicBool::new(false),
            changed: Box::new(changed),
        })
    }

    pub fn list(&self) -> Result<Vec<Task>, String> {
        lock(&self.store).list().map_err(database)
    }

    pub fn get(&self, id: i64) -> Result<Task, String> {
        lock(&self.store)
            .get(id)
            .map_err(database)?
            .ok_or_else(|| "That task no longer exists.".into())
    }

    pub fn take_finished(&self) -> Vec<Finished> {
        std::mem::take(&mut lock(&self.finished))
    }

    pub fn create(&self, description: &str) -> Result<Task, String> {
        let description = description.trim();
        if description.is_empty() {
            return Err("Say what the task should do.".into());
        }
        if description.chars().count() > MAX_DESCRIPTION {
            return Err("That task is too long. Keep it under 2000 characters.".into());
        }
        let task = lock(&self.store).add(description).map_err(database)?;
        self.wake();
        Ok(task)
    }

    /// Changes one task, if `change` accepts it as it now is.
    fn update(&self, id: i64, change: impl FnOnce(&mut Task) -> Result<(), String>) -> Result<Task, String> {
        let task = {
            let store = lock(&self.store);
            let mut task = store.get(id).map_err(database)?.ok_or("That task no longer exists.")?;
            let was = task.state;
            change(&mut task)?;
            store.save(&task).map_err(database)?;
            if task.state.is_final() && !was.is_final() {
                lock(&self.finished).push(Finished {
                    id,
                    state: task.state,
                    description: task.description.clone(),
                });
            }
            task
        };
        (self.changed)();
        Ok(task)
    }

    pub fn cancel(&self, id: i64) -> Result<(), String> {
        let running = lock(&self.running);
        self.update(id, |task| {
            task.become_(State::Cancelled)?;
            task.note.clear();
            Ok(())
        })?;
        if let Some((current, stop)) = running.as_ref()
            && *current == id
        {
            stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    /// The user lets a held task go on.
    pub fn allow(&self, id: i64) -> Result<(), String> {
        self.update(id, |task| {
            let Some(why) = task.waiting.take() else {
                return Err("That task is not waiting for you.".into());
            };
            // Starting a task held after a restart does not approve its steps.
            if let Some(index) = task.next_step()
                && task.steps[index].action.approval(&task.steps[index].detail) == Some(why)
            {
                lock(&self.allowed).insert((id, index));
            }
            task.note.clear();
            Ok(())
        })?;
        self.wake();
        Ok(())
    }

    /// A new task with the same instruction as one that did not complete.
    pub fn retry(&self, id: i64) -> Result<Task, String> {
        let old = self.get(id)?;
        if !matches!(old.state, State::Failed | State::Cancelled) {
            return Err("Only a failed or cancelled task can be retried.".into());
        }
        self.create(&old.description)
    }

    pub fn remove(&self, id: i64) -> Result<(), String> {
        if !lock(&self.store).hide(id).map_err(database)? {
            return Err("Cancel the task before removing it.".into());
        }
        (self.changed)();
        Ok(())
    }

    fn wake(&self) {
        *lock(&self.work.0) = true;
        self.work.1.notify_all();
        (self.changed)();
    }

    /// Runs tasks on a thread of their own until [`Self::shutdown`].
    pub fn start(self: &Arc<Self>, tools: impl Tools + 'static) -> std::io::Result<()> {
        let manager = self.clone();
        thread::Builder::new().name("primus-tasks".into()).spawn(move || {
            while !manager.closing.load(Ordering::SeqCst) {
                if manager.run_next(&tools) {
                    continue;
                }
                let mut work = lock(&manager.work.0);
                while !*work && !manager.closing.load(Ordering::SeqCst) {
                    work = manager.work.1.wait(work).unwrap_or_else(|e| e.into_inner());
                }
                *work = false;
            }
        })?;
        Ok(())
    }

    /// Stops the worker. The task it was on is recorded as interrupted.
    pub fn shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some((id, stop)) = lock(&self.running).as_ref() {
            stop.store(true, Ordering::SeqCst);
            let _ = self.update(*id, |task| task.fail(super::store::INTERRUPTED));
        }
        self.wake();
    }

    /// Takes the next ready task as far as it can go. False if there is none.
    pub fn run_next(&self, tools: &dyn Tools) -> bool {
        let (id, stop) = {
            let mut running = lock(&self.running);
            if self.closing.load(Ordering::SeqCst) {
                return false;
            }
            let Ok(Some(next)) = lock(&self.store).next_ready() else {
                return false;
            };
            // A damaged record is saved as failed, so it cannot block the queue.
            if next.state != State::Pending {
                return lock(&self.store).save(&next).is_ok();
            }
            let started = self.update(next.id, |task| {
                task.become_(State::Running)?;
                task.note = "Starting".into();
                Ok(())
            });
            if started.is_err() {
                return false;
            }
            let stop = Arc::new(AtomicBool::new(false));
            *running = Some((next.id, stop.clone()));
            (next.id, stop)
        };
        // A panic in a tool fails its task, not the queue.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(id, tools, &stop)))
            .unwrap_or_else(|_| Err("The task stopped unexpectedly.".into()));
        if let Err(why) = outcome
            && !stop.load(Ordering::SeqCst)
        {
            // Refused if the task was cancelled meanwhile.
            let _ = self.update(id, |task| task.fail(why));
        }
        *lock(&self.running) = None;
        true
    }

    /// Changes a task only while it is still the running one.
    fn progress(&self, id: i64, change: impl FnOnce(&mut Task)) -> Result<Task, String> {
        self.update(id, |task| {
            if task.state != State::Running {
                return Err("The task is no longer running.".into());
            }
            change(task);
            Ok(())
        })
    }

    fn run(&self, id: i64, tools: &dyn Tools, stop: &Arc<AtomicBool>) -> Result<(), String> {
        let mut task = self.get(id)?;
        if task.steps.is_empty() {
            self.progress(id, |t| {
                t.progress = 5;
                t.note = "Planning".into();
            })?;
            let prompt = planner::prompt(&task.description);
            let raw = tools.ask(&prompt, false, stop)?;
            let steps = match planner::parse(&raw) {
                Ok(steps) => steps,
                // A refusal is an answer; only a badly formed plan is retried.
                Err(why) if raw.contains("\"unsupported\"") => return Err(why),
                Err(why) => {
                    let again = format!("{prompt}\nYour previous reply was rejected: {why} Reply with corrected JSON.");
                    planner::parse(&tools.ask(&again, false, stop)?)?
                }
            };
            task = self.progress(id, |t| {
                t.steps = steps;
                t.progress = 10;
            })?;
        }
        while let Some(index) = task.next_step() {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let step = task.steps[index].clone();
            let count = task.steps.len();
            if let Some(why) = step.action.approval(&step.detail)
                && !lock(&self.allowed).remove(&(id, index))
            {
                self.update(id, |t| {
                    t.become_(State::Pending)?;
                    t.note = "Waiting for your approval".into();
                    t.waiting = Some(why);
                    Ok(())
                })?;
                return Ok(());
            }
            task = self.progress(id, |t| {
                t.note = format!("Step {} of {count}: {}", index + 1, label(&step))
            })?;
            let done = &task.steps[..index];
            let output = match step.action {
                Action::Think | Action::Search => {
                    let prompt = planner::step_prompt(&task.description, done, &step.detail);
                    let text = tools.ask(&prompt, step.action == Action::Search, stop)?;
                    if text.trim().is_empty() {
                        return Err("Gemini returned an empty reply.".into());
                    }
                    text
                }
                Action::Open => tools.open_app(&step.detail)?,
                Action::Save => {
                    let text = latest_text(done).ok_or("There is nothing to save.")?;
                    tools.save(&step.detail, text)?
                }
            };
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            task = self.progress(id, |t| {
                t.steps[index].output = Some(output);
                t.progress = (10 + 90 * (index + 1) / count) as u8;
            })?;
        }
        let result = result(&task.steps);
        self.update(id, |t| {
            t.become_(State::Completed)?;
            t.progress = 100;
            t.note.clear();
            t.result = Some(result);
            Ok(())
        })?;
        Ok(())
    }
}

fn label(step: &Step) -> String {
    let short: String = step.detail.chars().take(80).collect();
    match step.action {
        Action::Think => short,
        Action::Search => format!("searching: {short}"),
        Action::Open => format!("opening {short}"),
        Action::Save => format!("saving {short}"),
    }
}

fn latest_text(done: &[Step]) -> Option<&str> {
    done.iter()
        .rev()
        .filter(|s| matches!(s.action, Action::Think | Action::Search))
        .find_map(|s| s.output.as_deref())
}

/// The last thing written, and what was done with it.
fn result(steps: &[Step]) -> String {
    let actions = steps
        .iter()
        .filter(|s| matches!(s.action, Action::Open | Action::Save))
        .filter_map(|s| s.output.as_deref());
    latest_text(steps)
        .into_iter()
        .chain(actions)
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests;
