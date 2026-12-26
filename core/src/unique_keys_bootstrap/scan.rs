//! Read-only listing of a repository, grouped by directory.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Directories that hold dependencies or build output, never a project's own migrations. Hidden
/// directories are skipped too.
const SKIPPED: &[&str] = &[
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    "venv",
    "__pycache__",
    "site-packages",
];
const MAX_DEPTH: usize = 12;
/// Only this much of a file is read to recognise it.
const MAX_READ: u64 = 256 * 1024;

pub(super) struct Repo {
    root: PathBuf,
    /// Relative `/`-separated directory (`""` is the root) to its file names, sorted.
    pub dirs: BTreeMap<String, Vec<String>>,
    pub unreadable: Vec<String>,
}

impl Repo {
    pub fn read(root: &Path) -> std::io::Result<Self> {
        let mut repo = Repo {
            root: root.to_path_buf(),
            dirs: BTreeMap::new(),
            unreadable: Vec::new(),
        };
        let entries = std::fs::read_dir(root)?;
        repo.walk(String::new(), entries, 0);
        Ok(repo)
    }

    fn walk(&mut self, dir: String, entries: std::fs::ReadDir, depth: usize) {
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            // A symlink is neither, so it is never followed.
            if kind.is_file() {
                names.push(name);
            } else if kind.is_dir()
                && depth < MAX_DEPTH
                && !name.starts_with('.')
                && !SKIPPED.contains(&name.as_str())
            {
                let child = join(&dir, &name);
                match std::fs::read_dir(entry.path()) {
                    Ok(inner) => self.walk(child, inner, depth + 1),
                    Err(_) => self.unreadable.push(child),
                }
            }
        }
        names.sort();
        self.dirs.insert(dir, names);
    }

    /// Whether `dir` holds a file called `name`.
    pub fn has(&self, dir: &str, name: &str) -> bool {
        self.dirs
            .get(dir)
            .is_some_and(|names| names.iter().any(|n| n == name))
    }

    /// The head of a file, or empty when it cannot be read.
    pub fn text(&self, dir: &str, name: &str) -> String {
        let mut bytes = Vec::new();
        if let Ok(file) = std::fs::File::open(self.root.join(join(dir, name))) {
            // A partial read is still usable for recognition.
            let _ = file.take(MAX_READ).read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Every file as a relative path.
    pub fn files(&self) -> impl Iterator<Item = String> + '_ {
        self.dirs
            .iter()
            .flat_map(|(dir, names)| names.iter().map(move |n| join(dir, n)))
    }
}

pub(super) fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The parent of a relative directory; `None` for the root.
pub(super) fn parent(dir: &str) -> Option<&str> {
    if dir.is_empty() {
        None
    } else {
        Some(dir.rsplit_once('/').map_or("", |(head, _)| head))
    }
}

pub(super) fn base(dir: &str) -> &str {
    dir.rsplit('/').next().unwrap_or(dir)
}
