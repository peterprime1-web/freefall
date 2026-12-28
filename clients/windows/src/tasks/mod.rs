//! The Task Manager: instructions carried out in the background, apart from
//! the conversation.
//!
//! - [`model`]: a task, its steps and the states it may move between.
//! - [`store`]: the local SQLite record, and recovery after a restart.
//! - [`planner`]: turns an instruction into typed steps with the model.
//! - [`manager`]: the queue and the agent's plan, act, check, replan cycle.
//! - [`tools`]: the registry of what a step may use.
//! - [`project`]: reading, changing and testing code in the allowed folders.
//!
//! The model never supplies anything that is executed as written: a plan may
//! only name the tools in [`tools::TOOLS`], and there is none that runs a
//! command of its choosing. New tools are added there, as an
//! [`model::Action`] and a case in the manager.

pub mod manager;
pub mod model;
pub mod planner;
pub mod project;
pub mod schedule;
pub mod store;
pub mod tools;

pub use manager::{Manager, Tools};
pub use model::{Action, State, Step, Task, from_request};
pub use schedule::Schedule;

use std::{io::Write, path::Path, path::PathBuf};

/// Writes `content` to a new file in `dir`. An existing file is never
/// replaced: a number is added to the name instead. `name` must already have
/// passed [`planner::parse`].
pub fn save_new(dir: &Path, name: &str, content: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, "txt"));
    for number in 1..100 {
        let path = if number == 1 {
            dir.join(name)
        } else {
            dir.join(format!("{stem} ({number}).{extension}"))
        };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::AlreadyExists.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_never_replaces_a_file() {
        let dir = std::env::temp_dir().join(format!("primus-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = save_new(&dir, "notes.md", "one").unwrap();
        let second = save_new(&dir, "notes.md", "two").unwrap();
        assert_eq!(second.file_name().unwrap(), "notes (2).md");
        assert_eq!(std::fs::read_to_string(first).unwrap(), "one");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
