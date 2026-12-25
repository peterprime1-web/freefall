//! Typed file changes. A batch is validated as a whole before anything moves,
//! nothing is ever overwritten, deleting means the Recycle Bin, and every
//! change is recorded so it can be undone.
use super::{
    access::{Access, display},
    search::{same_content, seconds},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
};

pub const MAX_OPS: usize = 200;
const HISTORY: usize = 50;

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    CreateFolder(PathBuf),
    CreateFile(PathBuf, Vec<u8>),
    /// Also a rename.
    Move(PathBuf, PathBuf),
    Copy(PathBuf, PathBuf),
    Recycle(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    /// Only adds something new.
    Low,
    /// Changes where existing files are.
    Moderate,
    /// Removes files.
    High,
}

pub fn risk(op: &Op) -> Risk {
    match op {
        Op::CreateFolder(_) | Op::CreateFile(..) => Risk::Low,
        Op::Move(..) | Op::Copy(..) => Risk::Moderate,
        Op::Recycle(_) => Risk::High,
    }
}

pub fn describe(op: &Op) -> String {
    match op {
        Op::CreateFolder(p) => format!("Create folder {}", display(p)),
        Op::CreateFile(p, _) => format!("Create file {}", display(p)),
        Op::Move(a, b) if a.parent() == b.parent() => format!(
            "Rename {} to {}",
            display(a),
            b.file_name().unwrap_or_default().to_string_lossy()
        ),
        Op::Move(a, b) => format!("Move {} to {}", display(a), display(b)),
        Op::Copy(a, b) => format!("Copy {} to {}", display(a), display(b)),
        Op::Recycle(p) => format!("Send to Recycle Bin: {}", display(p)),
    }
}

/// The system's Recycle Bin.
pub trait Trash {
    fn recycle(&self, path: &Path) -> Result<(), String>;
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Checks every path against the allowed folders and returns the batch with
/// real paths. One bad entry refuses the whole batch.
pub fn validate(ops: Vec<Op>, access: &Access) -> Result<Vec<Op>, String> {
    if ops.len() > MAX_OPS {
        return Err(format!("That is more than {MAX_OPS} changes at once. Narrow it down."));
    }
    let mut made: HashSet<String> = HashSet::new();
    let mut taken: HashSet<PathBuf> = HashSet::new();
    let key = |p: &Path| p.to_string_lossy().to_lowercase();
    let mut out = Vec::new();
    for op in ops {
        let source = |p: &Path, taken: &mut HashSet<PathBuf>| -> Result<PathBuf, String> {
            let real = access.check(p)?;
            // Windows drops these endings and could act on a different file.
            if real
                .components()
                .any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().ends_with(['.', ' '])))
            {
                return Err(format!(
                    "{} has a name ending in a dot or space; Primus leaves it alone.",
                    display(p)
                ));
            }
            let meta = fs::symlink_metadata(p).map_err(|_| format!("{} no longer exists.", display(p)))?;
            if meta.file_type().is_symlink() {
                return Err(format!("{} is a link; Primus leaves links alone.", display(p)));
            }
            if access.roots().contains(&real) {
                return Err("An allowed folder itself cannot be changed.".into());
            }
            if !taken.insert(real.clone()) {
                return Err(format!("{} appears twice in the plan.", display(p)));
            }
            Ok(real)
        };
        let destination = |p: &Path, made: &mut HashSet<String>| -> Result<PathBuf, String> {
            let real = access.check(p)?;
            if exists(&real) || !made.insert(key(&real)) {
                return Err(format!(
                    "{} already exists. Primus never overwrites files.",
                    display(&real)
                ));
            }
            Ok(real)
        };
        out.push(match op {
            Op::CreateFolder(p) => Op::CreateFolder(destination(&p, &mut made)?),
            Op::CreateFile(p, bytes) => Op::CreateFile(destination(&p, &mut made)?, bytes),
            Op::Move(a, b) => {
                let from = source(&a, &mut taken)?;
                let to = destination(&b, &mut made)?;
                if to.starts_with(&from) {
                    return Err("A folder cannot be moved into itself.".into());
                }
                Op::Move(from, to)
            }
            Op::Copy(a, b) => {
                let from = source(&a, &mut taken)?;
                if !from.is_file() {
                    return Err("Primus copies files, not whole folders.".into());
                }
                Op::Copy(from, destination(&b, &mut made)?)
            }
            Op::Recycle(p) => Op::Recycle(source(&p, &mut taken)?),
        });
    }
    Ok(out)
}

/// Folders that must exist before `path`, outermost first.
fn missing_parents(path: &Path) -> Vec<PathBuf> {
    let mut missing: Vec<PathBuf> = path
        .ancestors()
        .skip(1)
        .take_while(|p| !exists(p))
        .map(Path::to_path_buf)
        .collect();
    missing.reverse();
    missing
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let fail = |_| format!("Could not create {}.", display(path));
    // Fails if anything is already there.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(fail)?;
    if file.write_all(bytes).and_then(|()| file.sync_all()).is_err() {
        drop(file);
        // Ours and incomplete.
        let _ = fs::remove_file(path);
        return Err(format!("Could not finish writing {}.", display(path)));
    }
    Ok(())
}

fn copy_new(from: &Path, to: &Path) -> Result<(), String> {
    let bytes = fs::read(from).map_err(|_| format!("Could not read {}.", display(from)))?;
    write_new(to, &bytes)?;
    if !same_content(from, to) {
        let _ = fs::remove_file(to);
        return Err(format!("The copy of {} did not match.", display(from)));
    }
    Ok(())
}

fn move_one(from: &Path, to: &Path) -> Result<(), String> {
    // Renaming would replace an existing file, so look first.
    if exists(to) {
        return Err(format!("{} already exists.", display(to)));
    }
    fs::rename(from, to).map_err(|e| {
        if e.kind() == std::io::ErrorKind::CrossesDevices {
            // Moving across drives means deleting the original for good.
            format!("{} is on another drive. Ask me to copy it instead.", display(from))
        } else {
            format!("Could not move {}. It may be open in another app.", display(from))
        }
    })
}

/// What a finished change left behind, enough to reverse it.
fn record(kind: &str, from: Option<&Path>, to: &Path) -> Value {
    let meta = fs::metadata(to).ok();
    json!({
        "kind": kind,
        "from": from.map(|p| p.to_string_lossy()),
        "to": to.to_string_lossy(),
        "size": meta.as_ref().map_or(0, fs::Metadata::len),
        "modified": meta.map_or(0, |m| seconds(m.modified())),
    })
}

pub struct Report {
    pub done: Vec<String>,
    /// Why the batch stopped early.
    pub stopped: Option<String>,
}

/// Runs a validated batch in order, stopping at the first failure or when
/// `stop` says so. Completed changes are written to `journal` either way.
pub fn execute(ops: &[Op], trash: &dyn Trash, journal: &Path, now: i64, stop: &dyn Fn() -> bool) -> Report {
    let mut report = Report {
        done: Vec::new(),
        stopped: None,
    };
    let mut entries = Vec::new();
    let earlier = history(journal);
    // Saved after every change, so closing Primus part way keeps the record.
    let keep = |entries: &[Value], done: &[String]| {
        if entries.is_empty() {
            return Ok(());
        }
        let mut batches = earlier.clone();
        batches.push(json!({"when":now,"summary":done,"entries":entries}));
        let skip = batches.len().saturating_sub(HISTORY);
        save(journal, &batches[skip..])
    };
    let mut unsaved = false;
    for op in ops {
        if stop() {
            report.stopped = Some("Stopped.".into());
            break;
        }
        let result = (|| -> Result<(), String> {
            let destination = match op {
                Op::CreateFolder(p) | Op::CreateFile(p, _) | Op::Move(_, p) | Op::Copy(_, p) => Some(p),
                Op::Recycle(_) => None,
            };
            for folder in destination.map(|p| missing_parents(p)).unwrap_or_default() {
                fs::create_dir(&folder).map_err(|_| format!("Could not create {}.", display(&folder)))?;
                entries.push(record("folder", None, &folder));
            }
            match op {
                Op::CreateFolder(p) => {
                    fs::create_dir(p).map_err(|_| format!("Could not create {}.", display(p)))?;
                    entries.push(record("folder", None, p));
                }
                Op::CreateFile(p, bytes) => {
                    write_new(p, bytes)?;
                    entries.push(record("file", None, p));
                }
                Op::Move(a, b) => {
                    move_one(a, b)?;
                    if exists(a) || !exists(b) {
                        return Err(format!("Could not confirm the move of {}.", display(a)));
                    }
                    entries.push(record("move", Some(a), b));
                }
                Op::Copy(a, b) => {
                    copy_new(a, b)?;
                    entries.push(record("file", None, b));
                }
                Op::Recycle(p) => {
                    trash.recycle(p)?;
                    if exists(p) {
                        return Err(format!("{} was not removed.", display(p)));
                    }
                    entries.push(json!({"kind":"recycled","to":p.to_string_lossy()}));
                }
            }
            Ok(())
        })();
        let failed = match result {
            Ok(()) => {
                report.done.push(describe(op));
                None
            }
            Err(error) => Some(error),
        };
        // Also after a failure: it may have created folders.
        unsaved |= keep(&entries, &report.done).is_err();
        if failed.is_some() {
            report.stopped = failed;
            break;
        }
    }
    if unsaved {
        report.stopped = Some("The changes were made, but their undo record could not be saved.".into());
    }
    report
}

/// Recorded batches, oldest first.
pub fn history(journal: &Path) -> Vec<Value> {
    fs::read_to_string(journal)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save(journal: &Path, batches: &[Value]) -> Result<(), String> {
    if let Some(parent) = journal.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string(batches).map_err(|e| e.to_string())?;
    fs::write(journal, text).map_err(|e| e.to_string())
}

/// Reverses the latest batch as far as is safe. Anything changed since is left
/// alone and reported. What failed or was not reached stays on record.
pub fn undo(
    journal: &Path,
    access: &Access,
    trash: &dyn Trash,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<String>, String> {
    let mut batches = history(journal);
    let mut batch = batches.pop().ok_or("There is nothing to undo.")?;
    let mut report = Vec::new();
    let mut remaining = Vec::new();
    for entry in batch["entries"].as_array().into_iter().flatten().rev() {
        if stop() {
            remaining.push(entry.clone());
            continue;
        }
        let kind = entry["kind"].as_str().unwrap_or_default();
        let to = PathBuf::from(entry["to"].as_str().unwrap_or_default());
        if kind == "recycled" {
            report.push(format!("Restore {} from the Recycle Bin yourself.", display(&to)));
            continue;
        }
        if access.check(&to).is_err() {
            report.push(format!("Left {}: its folder is no longer allowed.", display(&to)));
            remaining.push(entry.clone());
            continue;
        }
        let unchanged = fs::metadata(&to).is_ok_and(|m| {
            m.len() == entry["size"].as_u64().unwrap_or_default()
                && seconds(m.modified()) == entry["modified"].as_i64().unwrap_or_default()
        });
        let outcome = match kind {
            "folder" => match fs::remove_dir(&to) {
                Ok(()) => Ok(format!("Removed empty folder {}", display(&to))),
                Err(_) if remaining.is_empty() => Ok(format!("Left folder {}: it is not empty.", display(&to))),
                Err(_) => Err(format!("Left folder {} for now.", display(&to))),
            },
            "file" if unchanged => trash
                .recycle(&to)
                .map(|()| format!("Sent the new file {} to the Recycle Bin", display(&to)))
                .map_err(|e| format!("Left {}: {e}", display(&to))),
            "move" => {
                let from = PathBuf::from(entry["from"].as_str().unwrap_or_default());
                access
                    .check(&from)
                    .and_then(|_| {
                        if let Some(parent) = from.parent() {
                            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                        }
                        move_one(&to, &from)
                    })
                    .map(|()| format!("Moved back to {}", display(&from)))
                    .map_err(|e| format!("Left {}: {e}", display(&to)))
            }
            _ => Ok(format!("Left {}: it changed since Primus made it.", display(&to))),
        };
        match outcome {
            Ok(line) => report.push(line),
            Err(line) => {
                report.push(line);
                remaining.push(entry.clone());
            }
        }
    }
    if !remaining.is_empty() {
        remaining.reverse();
        batch["entries"] = Value::Array(remaining);
        batches.push(batch);
        report.push("Some changes remain. Ask me to undo again once the problem is cleared.".into());
    }
    save(journal, &batches)?;
    Ok(report)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::access::tests::Temp;
    use super::*;
    use std::cell::RefCell;

    /// A Recycle Bin that only remembers, inside temporary folders.
    #[derive(Default)]
    pub struct FakeTrash(pub RefCell<Vec<PathBuf>>);
    impl Trash for FakeTrash {
        fn recycle(&self, path: &Path) -> Result<(), String> {
            fs::remove_file(path).map_err(|e| e.to_string())?;
            self.0.borrow_mut().push(path.into());
            Ok(())
        }
    }

    #[test]
    fn moves_copies_and_new_files_are_verified_and_undone() {
        let t = Temp::new();
        let store = Temp::new();
        let journal = store.0.join("history.json");
        let a = t.file("a.txt", "alpha");
        let b = t.file("b.txt", "beta");
        let ops = validate(
            vec![
                Op::Move(a.clone(), t.0.join("Research/a.txt")),
                Op::Copy(b.clone(), t.0.join("b copy.txt")),
                Op::CreateFile(t.0.join("new.md"), b"hi".to_vec()),
            ],
            &t.access(),
        )
        .expect("valid");
        let trash = FakeTrash::default();
        let report = execute(&ops, &trash, &journal, 1, &|| false);
        assert!(report.stopped.is_none(), "{:?}", report.stopped);
        assert_eq!(report.done.len(), 3);
        assert_eq!(
            fs::read_to_string(t.0.join("Research/a.txt")).ok().as_deref(),
            Some("alpha")
        );
        assert!(!a.exists());
        undo(&journal, &t.access(), &trash, &|| false).expect("undo");
        assert_eq!(fs::read_to_string(&a).ok().as_deref(), Some("alpha"));
        assert!(!t.0.join("Research").exists() && !t.0.join("new.md").exists());
        assert!(!t.0.join("b copy.txt").exists() && b.exists());
        assert!(undo(&journal, &t.access(), &trash, &|| false).is_err());
    }

    #[test]
    fn nothing_is_overwritten_or_taken_outside() {
        let (t, other) = (Temp::new(), Temp::new());
        let a = t.file("a.txt", "a");
        let b = t.file("b.txt", "b");
        let access = t.access();
        for ops in [
            vec![Op::Move(a.clone(), b.clone())],
            vec![Op::Copy(a.clone(), b.clone())],
            vec![Op::CreateFile(a.clone(), Vec::new())],
            vec![Op::Move(a.clone(), other.0.join("a.txt"))],
            vec![Op::Recycle(other.file("x", "x"))],
            vec![Op::Recycle(t.0.clone())],
            vec![Op::Move(a.clone(), t.0.join("c")), Op::Move(b.clone(), t.0.join("C"))],
            vec![Op::Recycle(a.clone()), Op::Recycle(a.clone())],
        ] {
            assert!(validate(ops.clone(), &access).is_err(), "{ops:?}");
        }
        assert_eq!(fs::read_to_string(&b).ok().as_deref(), Some("b"));
    }

    #[test]
    fn an_interrupted_batch_keeps_what_was_done_and_can_be_reversed() {
        let t = Temp::new();
        let store = Temp::new();
        let journal = store.0.join("history.json");
        let ops = validate(
            vec![
                Op::Move(t.file("1", "1"), t.0.join("moved1")),
                Op::Move(t.file("2", "2"), t.0.join("moved2")),
            ],
            &t.access(),
        )
        .expect("valid");
        let calls = std::cell::Cell::new(0);
        let stop = || {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        let report = execute(&ops, &FakeTrash::default(), &journal, 1, &stop);
        assert_eq!(report.done.len(), 1);
        assert!(report.stopped.is_some() && t.0.join("2").exists());
        undo(&journal, &t.access(), &FakeTrash::default(), &|| false).expect("undo");
        assert!(t.0.join("1").exists() && !t.0.join("moved1").exists());
    }

    #[test]
    fn undo_leaves_files_changed_since() {
        let t = Temp::new();
        let store = Temp::new();
        let journal = store.0.join("history.json");
        let ops = validate(vec![Op::CreateFile(t.0.join("n.txt"), b"a".to_vec())], &t.access()).expect("valid");
        execute(&ops, &FakeTrash::default(), &journal, 1, &|| false);
        fs::write(t.0.join("n.txt"), "my own words").expect("edit");
        let trash = FakeTrash::default();
        undo(&journal, &t.access(), &trash, &|| false).expect("undo");
        assert!(t.0.join("n.txt").exists() && trash.0.borrow().is_empty());
        assert!(risk(&Op::Recycle(t.0.clone())) > risk(&Op::Move(t.0.clone(), t.0.clone())));
    }

    #[test]
    fn an_undo_that_fails_can_be_tried_again() {
        let t = Temp::new();
        let store = Temp::new();
        let journal = store.0.join("history.json");
        let a = t.file("a", "a");
        let ops = validate(vec![Op::Move(a.clone(), t.0.join("b"))], &t.access()).expect("valid");
        execute(&ops, &FakeTrash::default(), &journal, 1, &|| false);
        // Something else now has the old name.
        t.file("a", "other");
        undo(&journal, &t.access(), &FakeTrash::default(), &|| false).expect("undo");
        assert_eq!(history(&journal).len(), 1);
        fs::remove_file(&a).expect("remove");
        undo(&journal, &t.access(), &FakeTrash::default(), &|| false).expect("undo");
        assert!(a.exists() && history(&journal).is_empty());
    }
}
