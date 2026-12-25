//! Finding files inside the allowed folders. Each search reads the folder
//! listing afresh; no index of the user's files is kept.
use super::{access::Access, access::private_dir, docs};
use std::{
    collections::HashMap,
    fs,
    hash::{DefaultHasher, Hasher},
    io::Read,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_FILES: usize = 20_000;
const MAX_DEPTH: usize = 12;
/// How many documents one content search opens.
const MAX_CONTENT_READS: usize = 400;
/// Build output and dependencies, which are never what the user means.
const NOISE: &[&str] = &[
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
];

#[derive(Clone, Debug)]
pub struct Entry {
    pub root: usize,
    pub path: PathBuf,
    /// Relative to its root, with `/` separators.
    pub relative: String,
    pub size: u64,
    pub modified: i64,
    pub created: i64,
    pub accessed: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub name: Vec<String>,
    /// Lower case, without the dot.
    pub extensions: Vec<String>,
    /// Part of the folder path.
    pub folder: Option<String>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Unix seconds.
    pub modified_after: Option<i64>,
    pub modified_before: Option<i64>,
    pub created_after: Option<i64>,
    pub not_opened_since: Option<i64>,
    pub contains: Option<String>,
    pub largest_first: bool,
}

pub struct Found {
    pub entries: Vec<Entry>,
    /// A limit stopped the search before everything was looked at.
    pub partial: bool,
}

pub fn seconds(time: std::io::Result<SystemTime>) -> i64 {
    time.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// Every file under the allowed folders. Links and junctions are not followed.
pub fn scan(access: &Access, stop: &dyn Fn() -> bool) -> Found {
    let mut entries = Vec::new();
    let mut partial = false;
    for (root, base) in access.roots().iter().enumerate() {
        let mut folders = vec![(base.clone(), 0)];
        while let Some((folder, depth)) = folders.pop() {
            if stop() || entries.len() >= MAX_FILES {
                return Found { entries, partial: true };
            }
            let Ok(children) = fs::read_dir(&folder) else {
                partial = true;
                continue;
            };
            for child in children.flatten() {
                // Does not follow links.
                let Ok(meta) = child.metadata() else { continue };
                let name = child.file_name().to_string_lossy().into_owned();
                if meta.is_dir() {
                    if private_dir(&name) || NOISE.contains(&name.to_lowercase().as_str()) {
                        continue;
                    }
                    if depth < MAX_DEPTH {
                        folders.push((child.path(), depth + 1));
                    } else {
                        partial = true;
                    }
                } else if meta.is_file() && !name.starts_with("~$") && entries.len() < MAX_FILES {
                    let path = child.path();
                    let relative = path
                        .strip_prefix(base)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    entries.push(Entry {
                        root,
                        path,
                        relative,
                        size: meta.len(),
                        modified: seconds(meta.modified()),
                        created: seconds(meta.created()),
                        accessed: seconds(meta.accessed()),
                    });
                }
            }
        }
    }
    Found { entries, partial }
}

pub fn extension(path: &Path) -> String {
    path.extension().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// The folder a file is in, starting from the allowed folder's name.
pub fn folder_of(access: &Access, e: &Entry) -> String {
    let root = access.roots().get(e.root).and_then(|r| r.file_name());
    let root = root.unwrap_or_default().to_string_lossy();
    let below = e.relative.rsplit_once('/').map_or("", |p| p.0);
    format!("{root}/{below}").trim_end_matches('/').to_lowercase()
}

fn matches(e: &Entry, q: &Query, folder: &str) -> bool {
    let relative = e.relative.to_lowercase();
    let name = relative.rsplit('/').next().unwrap_or_default();
    q.name.iter().all(|w| name.contains(&w.to_lowercase()))
        && (q.extensions.is_empty() || q.extensions.contains(&extension(&e.path)))
        && q.folder
            .as_ref()
            .is_none_or(|f| folder.contains(&f.replace('\\', "/").to_lowercase()))
        && q.min_size.is_none_or(|s| e.size >= s)
        && q.max_size.is_none_or(|s| e.size <= s)
        && q.modified_after.is_none_or(|t| e.modified >= t)
        && q.modified_before.is_none_or(|t| e.modified < t)
        && q.created_after.is_none_or(|t| e.created >= t)
        && q.not_opened_since.is_none_or(|t| e.accessed < t)
}

/// The files that fit, newest first unless asked for the largest.
pub fn search(access: &Access, q: &Query, stop: &dyn Fn() -> bool) -> Found {
    let mut found = scan(access, stop);
    found.entries.retain(|e| matches(e, q, &folder_of(access, e)));
    if q.largest_first {
        found.entries.sort_by_key(|e| std::cmp::Reverse(e.size));
    } else {
        found.entries.sort_by_key(|e| std::cmp::Reverse(e.modified));
    }
    if let Some(phrase) = q.contains.as_ref().map(|p| squash(p)) {
        let mut read = 0;
        let mut hits = Vec::new();
        for e in found.entries {
            if !docs::supported(&e.path) {
                continue;
            }
            if stop() || read >= MAX_CONTENT_READS {
                found.partial = true;
                break;
            }
            read += 1;
            if docs::extract(&e.path).is_ok_and(|s| s.iter().any(|s| squash(&s.text).contains(&phrase))) {
                hits.push(e);
            }
        }
        found.entries = hits;
    }
    found
}

/// Lower case with single spaces, so a phrase matches across line breaks.
fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn digest(path: &Path) -> std::io::Result<u64> {
    let mut file = fs::File::open(path)?;
    let mut hasher = DefaultHasher::new();
    let mut block = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            return Ok(hasher.finish());
        }
        hasher.write(&block[..n]);
    }
}

pub fn same_content(a: &Path, b: &Path) -> bool {
    let read = || -> std::io::Result<bool> {
        let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
        if a.metadata()?.len() != b.metadata()?.len() {
            return Ok(false);
        }
        let (mut x, mut y) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
        loop {
            let n = a.read(&mut x)?;
            if n == 0 {
                return Ok(true);
            }
            b.read_exact(&mut y[..n])?;
            if x[..n] != y[..n] {
                return Ok(false);
            }
        }
    };
    read().unwrap_or(false)
}

/// Groups of files with identical bytes, the oldest of each first.
pub fn duplicates(entries: &[Entry], stop: &dyn Fn() -> bool) -> Vec<Vec<Entry>> {
    let mut by_size: HashMap<u64, Vec<&Entry>> = HashMap::new();
    for e in entries.iter().filter(|e| e.size > 0) {
        by_size.entry(e.size).or_default().push(e);
    }
    let mut groups = Vec::new();
    for same_size in by_size.into_values().filter(|v| v.len() > 1) {
        let mut by_hash: HashMap<u64, Vec<&Entry>> = HashMap::new();
        for e in same_size {
            if stop() {
                return groups;
            }
            if let Ok(h) = digest(&e.path) {
                by_hash.entry(h).or_default().push(e);
            }
        }
        for mut candidates in by_hash.into_values().filter(|v| v.len() > 1) {
            candidates.sort_by_key(|e| (e.modified, e.relative.len()));
            // A matching hash is only a hint; the bytes decide.
            let first = candidates[0];
            let group: Vec<Entry> = candidates
                .into_iter()
                .filter(|e| same_content(&first.path, &e.path))
                .cloned()
                .collect();
            if group.len() > 1 {
                groups.push(group);
            }
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g[0].size * (g.len() as u64 - 1)));
    groups
}

#[cfg(test)]
mod tests {
    use super::super::access::tests::Temp;
    use super::*;

    fn names(found: &Found) -> Vec<String> {
        let mut n: Vec<String> = found.entries.iter().map(|e| e.relative.clone()).collect();
        n.sort();
        n
    }

    #[test]
    fn filters_by_name_type_folder_size_and_content() {
        let t = Temp::new();
        t.file("CSC 201 notes.txt", "software\nengineering basics");
        t.file("projects/app.js", "console.log(1)");
        t.file("projects/node_modules/x.js", "skip");
        t.file("big.bin", &"x".repeat(5000));
        let access = t.access();
        let find = |q: Query| names(&search(&access, &q, &|| false));
        assert_eq!(
            find(Query {
                name: vec!["csc".into(), "notes".into()],
                ..Default::default()
            }),
            ["CSC 201 notes.txt"]
        );
        assert_eq!(
            find(Query {
                extensions: vec!["js".into()],
                folder: Some("projects".into()),
                ..Default::default()
            }),
            ["projects/app.js"]
        );
        assert_eq!(
            find(Query {
                min_size: Some(4000),
                ..Default::default()
            }),
            ["big.bin"]
        );
        assert_eq!(
            find(Query {
                contains: Some("Software Engineering".into()),
                ..Default::default()
            }),
            ["CSC 201 notes.txt"]
        );
        assert!(
            find(Query {
                modified_before: Some(1000),
                ..Default::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn duplicates_are_identical_bytes_only() {
        let t = Temp::new();
        t.file("a.txt", "same");
        t.file("copy/a.txt", "same");
        t.file("b.txt", "diff");
        t.file("empty1", "");
        t.file("empty2", "");
        let groups = duplicates(&scan(&t.access(), &|| false).entries, &|| false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
    }
}
