//! Looking at, changing and testing a project inside the allowed folders.
//!
//! Every path goes through [`Access::check`]. A change replaces one exact piece
//! of an existing file and keeps a copy of the old one. Tests are one of a few
//! fixed commands chosen from the project's own files: no text from the model
//! is ever run.
use crate::files::access::{Access, display, private_dir, secret};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_FILES: usize = 400;
const MAX_DEPTH: usize = 8;
const MAX_HITS: usize = 60;
/// The most of one file the model sees, and so the largest it may change.
pub const MAX_READ: usize = 30_000;
const MAX_FILE_BYTES: u64 = 500_000;
const MAX_OUTPUT: usize = 8_000;
pub const TEST_TIMEOUT: Duration = Duration::from_secs(600);

const SKIP: [&str; 8] = [
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
];

/// The real location of something the plan named: a full path, a path under an
/// allowed folder (with or without its name), or a folder found inside one.
pub fn resolve(access: &Access, name: &str) -> Result<PathBuf, String> {
    let name = name.trim().trim_matches(['"', '\'']).trim_end_matches(['/', '\\']);
    if access.roots().is_empty() {
        return Err("No folders are allowed yet. Add them under Folders, then retry.".into());
    }
    let missing = || format!("Nothing called {name} is in your allowed folders.");
    if name.is_empty() {
        return Err(missing());
    }
    let path = Path::new(name);
    if path.is_absolute() {
        let real = access.check(path)?;
        return if real.exists() { Ok(real) } else { Err(missing()) };
    }
    let parts: Vec<&str> = name.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    let mut candidates = Vec::new();
    for root in access.roots() {
        candidates.push(root.join(parts.iter().collect::<PathBuf>()));
        if root.file_name().is_some_and(|n| same(&n.to_string_lossy(), parts[0])) {
            candidates.push(root.join(parts[1..].iter().collect::<PathBuf>()));
        }
    }
    // "Sazolu" may be a folder a few levels down.
    let mut level: Vec<PathBuf> = access.roots().to_vec();
    for _ in 0..3 {
        let mut next = Vec::new();
        for dir in &level {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten().take(500) {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) || skipped(&entry.file_name().to_string_lossy()) {
                    continue;
                }
                if same(&entry.file_name().to_string_lossy(), parts[0]) {
                    candidates.push(entry.path().join(parts[1..].iter().collect::<PathBuf>()));
                }
                next.push(entry.path());
            }
        }
        next.truncate(2_000);
        level = next;
    }
    candidates
        .into_iter()
        .filter(|c| c.exists())
        .find_map(|c| access.check(&c).ok())
        .ok_or_else(missing)
}

fn skipped(name: &str) -> bool {
    SKIP.contains(&name) || private_dir(name)
}

/// The readable files under `dir`. Links are not followed.
fn walk(dir: &Path, stop: &AtomicBool) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), 0)];
    while let Some((dir, depth)) = pending.pop() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let mut entries: Vec<_> = std::fs::read_dir(&dir).into_iter().flatten().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if kind.is_dir() && depth < MAX_DEPTH && !skipped(&name) {
                pending.push((entry.path(), depth + 1));
            } else if kind.is_file() && !secret(&entry.path()) {
                if files.len() == MAX_FILES {
                    return (files, true);
                }
                files.push(entry.path());
            }
        }
    }
    files.sort();
    (files, false)
}

fn folder(access: &Access, name: &str) -> Result<PathBuf, String> {
    let dir = resolve(access, name)?;
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err(format!("{name} is not a folder."))
    }
}

fn file(access: &Access, name: &str) -> Result<PathBuf, String> {
    let path = resolve(access, name)?;
    if !path.is_file() {
        return Err(format!("{name} is not a file."));
    }
    if secret(&path) {
        return Err(format!("{name} may hold passwords or keys, so it is not read."));
    }
    Ok(path)
}

fn text_of(path: &Path) -> Result<String, String> {
    let shown = display(path);
    if std::fs::metadata(path).map_or(0, |m| m.len()) > MAX_FILE_BYTES {
        return Err(format!("{shown} is too large to read."));
    }
    std::fs::read_to_string(path).map_err(|_| format!("{shown} is not a readable text file."))
}

pub fn list(access: &Access, name: &str, stop: &AtomicBool) -> Result<String, String> {
    let dir = folder(access, name)?;
    let (files, more) = walk(&dir, stop);
    let mut text = format!("Files in {}:\n", display(&dir));
    for path in &files {
        text.push_str(&path.strip_prefix(&dir).unwrap_or(path).to_string_lossy());
        text.push('\n');
    }
    if files.is_empty() {
        text.push_str("(none)\n");
    }
    if more {
        text.push_str("(and more)\n");
    }
    Ok(text)
}

/// `request` is "folder :: text to find".
pub fn grep(access: &Access, request: &str, stop: &AtomicBool) -> Result<String, String> {
    let (name, wanted) = request
        .split_once("::")
        .map(|(a, b)| (a.trim(), b.trim()))
        .filter(|(_, b)| !b.is_empty())
        .ok_or("A search needs \"folder :: text\".")?;
    let dir = folder(access, name)?;
    let wanted_lower = wanted.to_lowercase();
    let mut hits = Vec::new();
    for path in walk(&dir, stop).0 {
        let Ok(text) = text_of(&path) else { continue };
        for (number, line) in text.lines().enumerate() {
            if line.to_lowercase().contains(&wanted_lower) {
                let short: String = line.trim().chars().take(160).collect();
                hits.push(format!("{}:{}: {short}", display(&path), number + 1));
                if hits.len() == MAX_HITS {
                    return Ok(hits.join("\n"));
                }
            }
        }
    }
    Ok(if hits.is_empty() {
        format!("\"{wanted}\" was not found in {}.", display(&dir))
    } else {
        hits.join("\n")
    })
}

pub fn read(access: &Access, name: &str) -> Result<String, String> {
    let path = file(access, name)?;
    let text = text_of(&path)?;
    let mut shown: String = text.chars().take(MAX_READ).collect();
    if shown.len() < text.len() {
        shown.push_str("\n(the rest of the file was not read)");
    }
    Ok(format!("{}:\n{shown}", display(&path)))
}

/// Files that decide what a test run or a shell does are never changed.
fn protected(path: &Path) -> bool {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    const NAMES: [&str; 7] = [
        "package.json",
        "cargo.toml",
        "build.rs",
        "conftest.py",
        "setup.py",
        "makefile",
        "go.mod",
    ];
    const ENDINGS: [&str; 7] = [".ps1", ".bat", ".cmd", ".sh", ".csproj", ".vbs", ".reg"];
    NAMES.contains(&name.as_str())
        || ENDINGS.iter().any(|e| name.ends_with(e))
        || path.components().any(|c| {
            let c = c.as_os_str().to_string_lossy();
            c == ".git" || c == ".github"
        })
}

/// A change the user has been shown, ready to apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub old: String,
    pub new: String,
    /// What the file was when the change was worked out.
    pub before: u64,
}

fn fingerprint(text: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    text.hash(&mut hash);
    hash.finish()
}

/// The file to change and its whole text, for the model to work from.
pub fn editable(access: &Access, name: &str) -> Result<(PathBuf, String), String> {
    let path = file(access, name)?;
    if protected(&path) {
        return Err(format!(
            "{} controls how code is built or run, so Primus does not change it.",
            display(&path)
        ));
    }
    let text = text_of(&path)?;
    if text.chars().count() > MAX_READ {
        return Err(format!("{} is too large to change safely.", display(&path)));
    }
    Ok((path, text))
}

/// Accepts a replacement only if it names exactly one place in the file.
pub fn change(path: PathBuf, text: &str, old: &str, new: &str) -> Result<Change, String> {
    let (mut old, mut new) = (old.to_string(), new.to_string());
    if text.contains("\r\n") {
        old = old.replace("\r\n", "\n").replace('\n', "\r\n");
        new = new.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    if old.is_empty() || old == new || text.matches(&old).count() != 1 {
        return Err("The proposed change did not match exactly one place in the file.".into());
    }
    Ok(Change {
        path,
        old,
        new,
        before: fingerprint(text),
    })
}

/// Applies a shown change if the file is still as it was, keeping a copy.
pub fn apply(access: &Access, change: &Change, backups: &Path, now: i64) -> Result<String, String> {
    let (path, text) = editable(access, &change.path.to_string_lossy())?;
    if path != change.path || fingerprint(&text) != change.before {
        return Err("The file changed after you were shown the edit, so nothing was written.".into());
    }
    std::fs::create_dir_all(backups).map_err(|e| format!("Could not keep a backup: {e}"))?;
    let backup = backups.join(format!(
        "{now}-{}",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    std::fs::write(&backup, &text).map_err(|e| format!("Could not keep a backup: {e}"))?;
    let updated = text.replacen(&change.old, &change.new, 1);
    std::fs::write(&path, updated).map_err(|e| format!("Could not write {}: {e}", display(&path)))?;
    Ok(format!(
        "Changed {}. The old copy is at {}.",
        display(&path),
        display(&backup)
    ))
}

/// The one test command for a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestRun {
    pub folder: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    /// Shown to the user before they allow it.
    pub shown: String,
}

fn has_extension(dir: &Path, extension: &str) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == extension))
}

pub fn detect(access: &Access, name: &str) -> Result<TestRun, String> {
    let dir = folder(access, name)?;
    let there = |file: &str| dir.join(file).is_file();
    let script = std::fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["scripts"]["test"].as_str().map(String::from));
    let (program, args, shown): (&str, &[&str], String) = if there("Cargo.toml") {
        ("cargo", &["test"], "cargo test".into())
    } else if let Some(script) = script {
        let program = if cfg!(windows) { "npm.cmd" } else { "npm" };
        (program, &["test"], format!("npm test (which runs: {script})"))
    } else if there("go.mod") {
        ("go", &["test", "./..."], "go test ./...".into())
    } else if there("pytest.ini") || there("pyproject.toml") || there("conftest.py") || dir.join("tests").is_dir() {
        let program = if cfg!(windows) { "python" } else { "python3" };
        (program, &["-m", "pytest", "-q"], format!("{program} -m pytest -q"))
    } else if has_extension(&dir, "sln") || has_extension(&dir, "csproj") {
        ("dotnet", &["test"], "dotnet test".into())
    } else {
        return Err(format!(
            "No tests Primus knows how to run were found in {}.",
            display(&dir)
        ));
    };
    Ok(TestRun {
        folder: dir,
        program: program.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        shown,
    })
}

fn keep(mut from: impl Read + Send + 'static, into: Arc<Mutex<Vec<u8>>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut block = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut block) {
            let mut kept = into.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend_from_slice(&block[..n]);
            let extra = kept.len().saturating_sub(MAX_OUTPUT);
            kept.drain(..extra);
        }
    })
}

/// Ends a test run and whatever it started.
fn kill(child: &mut std::process::Child) {
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs the tests. A failing run is a result to work from, not an error.
pub fn run(test: &TestRun, stop: &AtomicBool, limit: Duration) -> Result<String, String> {
    let mut command = Command::new(&test.program);
    command
        .args(&test.args)
        .current_dir(&test.folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start {}: {e}", test.program))?;
    let output = Arc::new(Mutex::new(Vec::new()));
    let readers = [
        child.stdout.take().map(|o| keep(o, output.clone())),
        child.stderr.take().map(|o| keep(o, output.clone())),
    ];
    let started = Instant::now();
    let status = loop {
        if stop.load(Ordering::SeqCst) {
            kill(&mut child);
            return Err("Cancelled.".into());
        }
        if started.elapsed() > limit {
            kill(&mut child);
            return Err("The tests took too long and were stopped.".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("The tests could not be watched: {e}")),
        }
    };
    // A process left behind may hold the pipes open, so do not wait for long.
    let waited = Instant::now();
    while readers.iter().flatten().any(|r| !r.is_finished()) && waited.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(20));
    }
    let output = output.lock().unwrap_or_else(|e| e.into_inner());
    let verdict = if status.success() { "passed" } else { "FAILED" };
    Ok(format!(
        "Tests {verdict} ({}).\n{}",
        test.shown,
        String::from_utf8_lossy(&output)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::access::tests::Temp;

    #[test]
    fn paths_stay_inside_the_allowed_folders() {
        let temp = Temp::new();
        temp.file("work/Sazolu/src/app.js", "let total = 1;\nlet other = 2;");
        temp.file("work/Sazolu/.env", "KEY=1");
        temp.file("work/Sazolu/node_modules/x.js", "total");
        let access = temp.access();
        let no = AtomicBool::new(false);
        let listing = list(&access, "sazolu", &no).unwrap();
        assert!(listing.contains("app.js") && !listing.contains(".env") && !listing.contains("node_modules"));
        assert!(grep(&access, "Sazolu :: TOTAL", &no).unwrap().contains("app.js"));
        assert!(read(&access, "Sazolu/src/app.js").unwrap().contains("other = 2"));
        assert!(read(&access, "Sazolu/.env").is_err());
        assert!(read(&access, "../outside").is_err());
        assert!(read(&access, "/etc/passwd").is_err());
    }

    #[test]
    fn a_change_is_exact_backed_up_and_refused_if_the_file_moved_on() {
        let temp = Temp::new();
        temp.file("p/a.py", "x = 1\r\ny = 1\r\n");
        temp.file("p/package.json", "{}");
        let access = temp.access();
        assert!(editable(&access, "p/package.json").is_err());
        let (path, text) = editable(&access, "p/a.py").unwrap();
        assert!(change(path.clone(), &text, "= 1", "= 2").is_err());
        let good = change(path.clone(), &text, "x = 1\ny", "x = 2\ny").unwrap();
        let backups = path.parent().unwrap().join("backups");
        apply(&access, &good, &backups, 7).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x = 2\r\ny = 1\r\n");
        assert_eq!(std::fs::read_to_string(backups.join("7-a.py")).unwrap(), text);
        assert!(apply(&access, &good, &backups, 8).is_err());
    }

    #[test]
    fn only_known_test_commands_are_chosen() {
        let temp = Temp::new();
        temp.file("js/package.json", r#"{"scripts":{"test":"vitest run"}}"#);
        temp.file("none/readme.md", "hi");
        let access = temp.access();
        let run = detect(&access, "js").unwrap();
        assert!(run.shown.contains("vitest run"));
        assert_eq!(run.args, ["test"]);
        assert!(detect(&access, "none").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_run_reports_failure_and_can_be_stopped() {
        let test = |args: &[&str]| TestRun {
            folder: std::env::temp_dir(),
            program: "sh".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            shown: "sh".into(),
        };
        let no = AtomicBool::new(false);
        let failed = run(&test(&["-c", "echo broke; exit 1"]), &no, TEST_TIMEOUT).unwrap();
        assert!(failed.contains("FAILED") && failed.contains("broke"));
        assert!(run(&test(&["-c", "sleep 30"]), &no, Duration::from_millis(200)).is_err());
        assert!(run(&test(&["-c", "sleep 30"]), &AtomicBool::new(true), TEST_TIMEOUT).is_err());
    }
}
