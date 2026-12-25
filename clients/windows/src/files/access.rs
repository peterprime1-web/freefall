//! The folders the user chose. Every path Primus reads or writes is resolved
//! first and must still be inside one of them.
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

/// Folder names that are never searched or written to.
const PRIVATE_DIRS: &[&str] = &[
    "appdata",
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".git",
    "$recycle.bin",
    "system volume information",
];
/// System locations that cannot be chosen.
const SYSTEM_DIRS: &[&str] = &["windows", "program files", "program files (x86)", "programdata"];

/// Files that usually hold passwords or keys: listed, never read.
pub fn secret(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let ext = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    let stem = name.split('.').next().unwrap_or_default();
    [
        "password",
        "passwd",
        "secret",
        "credential",
        "accesskey",
        "service-account",
        "serviceaccount",
        "private_key",
        "privatekey",
        "recovery code",
        "recovery-code",
        "seed phrase",
    ]
    .iter()
    .any(|word| name.contains(word))
        || ["token", "tokens", "id_ecdsa", "id_dsa"].contains(&stem)
        || ext == "env"
        || name.starts_with(".env")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || ["pem", "key", "pfx", "p12", "kdbx", "ppk", "keystore", "jks"].contains(&ext.as_str())
        || [".npmrc", ".netrc", ".pgpass", ".git-credentials"].contains(&name.as_str())
}

pub fn private_dir(name: &str) -> bool {
    PRIVATE_DIRS.contains(&name.to_lowercase().as_str())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Access {
    roots: Vec<PathBuf>,
}

impl Access {
    /// Folders that no longer exist are dropped.
    pub fn load(file: &Path) -> Access {
        let roots: Vec<String> = fs::read_to_string(file)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut access = Access::default();
        for root in roots.into_iter().map(PathBuf::from).filter(|p| p.is_dir()) {
            access.include(root);
        }
        access
    }

    pub fn save(&self, file: &Path) -> Result<(), String> {
        let roots: Vec<String> = self.roots.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(file, serde_json::to_string(&roots).map_err(|e| e.to_string())?)
            .map_err(|_| "Could not save the folder list.".into())
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Grants a folder. Whole drives, the user's profile folder and system
    /// folders are refused. `home` is the profile folder.
    pub fn add(&mut self, folder: &Path, home: Option<&Path>) -> Result<(), String> {
        let folder = fs::canonicalize(folder).map_err(|_| "That folder does not exist.")?;
        if !folder.is_dir() {
            return Err("Choose a folder, not a file.".into());
        }
        let parts: Vec<String> = folder
            .components()
            .filter_map(|c| match c {
                Component::Normal(n) => Some(n.to_string_lossy().to_lowercase()),
                _ => None,
            })
            .collect();
        if parts.is_empty() {
            return Err("A whole drive is too much. Choose a folder inside it.".into());
        }
        if SYSTEM_DIRS.contains(&parts[0].as_str()) || parts.iter().any(|p| private_dir(p)) {
            return Err("Primus does not work in system or private application folders.".into());
        }
        if home
            .and_then(|h| fs::canonicalize(h).ok())
            .is_some_and(|h| h.starts_with(&folder))
        {
            return Err("Choose folders such as Documents or Downloads, not your whole user folder.".into());
        }
        self.include(folder);
        Ok(())
    }

    /// Folders never overlap, so no file is ever seen twice.
    fn include(&mut self, folder: PathBuf) {
        if !self.roots.iter().any(|r| folder.starts_with(r)) {
            self.roots.retain(|r| !r.starts_with(&folder));
            self.roots.push(folder);
        }
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.roots.len() {
            self.roots.remove(index);
        }
    }

    /// The real location of `path` if it is allowed. It need not exist yet;
    /// its nearest existing folder is resolved, so links cannot lead out.
    pub fn check(&self, path: &Path) -> Result<PathBuf, String> {
        let refused = || format!("{} is outside the folders you allowed.", display(path));
        if path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
        {
            return Err(refused());
        }
        let mut existing = path;
        let mut tail = Vec::new();
        while fs::symlink_metadata(existing).is_err() {
            tail.push(existing.file_name().ok_or_else(refused)?);
            existing = existing.parent().ok_or_else(refused)?;
        }
        let mut real = fs::canonicalize(existing).map_err(|_| refused())?;
        for part in tail.into_iter().rev() {
            real.push(part);
        }
        let root = self.roots.iter().find(|r| real.starts_with(r)).ok_or_else(refused)?;
        let inside = real.strip_prefix(root).map_err(|_| refused())?;
        if inside
            .components()
            .any(|c| private_dir(&c.as_os_str().to_string_lossy()))
        {
            return Err(refused());
        }
        Ok(real)
    }
}

/// A path as the user writes it: without Windows' `\\?\` prefix.
pub fn display(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(share) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh temporary folder, removed when dropped.
    pub struct Temp(pub PathBuf);
    impl Temp {
        pub fn new() -> Temp {
            static N: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "primus-files-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("temp dir");
            Temp(fs::canonicalize(dir).expect("canonical"))
        }
        pub fn file(&self, name: &str, text: &str) -> PathBuf {
            let p = self.0.join(name);
            fs::create_dir_all(p.parent().expect("parent")).expect("dirs");
            fs::write(&p, text).expect("write");
            p
        }
        pub fn access(&self) -> Access {
            let mut a = Access::default();
            a.add(&self.0, None).expect("grant");
            a
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn only_granted_folders_are_reachable_and_revocation_applies() {
        let (inside, outside) = (Temp::new(), Temp::new());
        let file = inside.file("a.txt", "a");
        let other = outside.file("b.txt", "b");
        let mut access = inside.access();
        assert!(access.check(&file).is_ok());
        assert!(access.check(&inside.0.join("new/deeper.txt")).is_ok());
        assert!(access.check(&other).is_err());
        assert!(access.check(&inside.0.join("../x")).is_err());
        assert!(access.check(&inside.0.join(".git/config")).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside.0, inside.0.join("link")).expect("link");
            assert!(access.check(&inside.0.join("link/b.txt")).is_err());
            assert!(access.check(&inside.0.join("link/new.txt")).is_err());
        }
        access.remove(0);
        assert!(access.check(&file).is_err());
    }

    #[test]
    fn whole_drives_and_the_profile_folder_are_refused() {
        let home = Temp::new();
        let mut access = Access::default();
        assert!(access.add(Path::new("/"), None).is_err());
        assert!(access.add(&home.0, Some(&home.0)).is_err());
        fs::create_dir_all(home.0.join("AppData/Local")).expect("dirs");
        assert!(access.add(&home.0.join("AppData/Local"), Some(&home.0)).is_err());
        fs::create_dir_all(home.0.join("Documents")).expect("dirs");
        assert!(access.add(&home.0.join("Documents"), Some(&home.0)).is_ok());
    }

    #[test]
    fn overlapping_folders_are_merged() {
        let t = Temp::new();
        fs::create_dir_all(t.0.join("School")).expect("dirs");
        let mut access = Access::default();
        access.add(&t.0.join("School"), None).expect("child");
        access.add(&t.0, None).expect("parent");
        access.add(&t.0.join("School"), None).expect("again");
        assert_eq!(access.roots(), std::slice::from_ref(&t.0));
    }

    #[test]
    fn the_folder_list_survives_a_restart() {
        let t = Temp::new();
        let store = Temp::new();
        let file = store.0.join("folders.json");
        t.access().save(&file).expect("save");
        assert_eq!(Access::load(&file), t.access());
    }

    #[test]
    fn key_files_are_secret() {
        for name in [
            ".env",
            ".env.local",
            "server.pem",
            "id_rsa",
            "Passwords.kdbx",
            "passwords.txt",
            "secrets.yaml",
            "client_secret_1.json",
            "credentials.csv",
            "accessKeys.csv",
        ] {
            assert!(secret(Path::new(name)), "{name}");
        }
        assert!(!secret(Path::new("notes.txt")));
    }
}
