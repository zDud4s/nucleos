//! The PURE detector: collisions of one unique-key set between a base and a branch.

use std::collections::BTreeMap;

use regex::Regex;

use super::config::{Compare, Kind, UniqueKeySet};
use super::{alembic, django};

/// One file handed to the detector. `content` is only read for `graph` sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub content: Option<String>,
}

impl FileEntry {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            content: None,
        }
    }
    pub fn with_content(path: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            content: Some(content.into()),
        }
    }
}

impl From<&str> for FileEntry {
    fn from(path: &str) -> Self {
        Self::new(path)
    }
}

/// What kind of problem a [`Collision`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollisionKind {
    /// The same key in distinct files.
    DuplicateKey,
    /// `sequential` only: `key` is missing between its neighbours (`files`).
    Gap,
    /// `graph` only: more than one head; `key` lists them, `files` are the head files.
    MultipleHeads,
}

/// One collision, ready to print: the set, the key and the distinct files involved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collision {
    pub set: String,
    pub key: String,
    pub kind: CollisionKind,
    pub files: Vec<String>,
    pub recipe: String,
}

impl Collision {
    /// A one-line message naming set, key and files, then the recipe.
    pub fn message(&self) -> String {
        let what = match self.kind {
            CollisionKind::DuplicateKey => "key repeated",
            CollisionKind::Gap => "key missing (gap)",
            CollisionKind::MultipleHeads => "multiple heads",
        };
        format!(
            "unique_keys `{}`: {what} `{}` in {}. Recipe: {}",
            self.set,
            self.key,
            self.files.join(", "),
            self.recipe
        )
    }
}

/// The recipe hint for the set's kind and tool.
pub fn recipe(set: &UniqueKeySet) -> String {
    match set.kind {
        Kind::Timestamp => "timestamp ids: regenerate the id of the newer file with the tool's \
                            generator; nothing is renumbered"
            .to_owned(),
        Kind::Graph => {
            let cmd = match set.tool.as_str() {
                "alembic" => "`alembic merge heads`",
                "django" => "`manage.py makemigrations --merge`",
                _ => "the tool's merge command",
            };
            format!("graph: run {cmd} to create the merge revision, then re-run the gate")
        }
        Kind::Sequential if set.tool == "unknown" => {
            "unknown tool: open a decision for the owner; nothing is renumbered".to_owned()
        }
        Kind::Sequential => "sequential: renumber only files never applied anywhere (not on the \
                             base branch, any tag or a declared environment); otherwise open a \
                             decision"
            .to_owned(),
    }
}

/// The normalised key of `path` (matched on its base name, or for Prisma's `migration.sql` on its
/// directory's), or `None` if it has none.
pub(super) fn key_of(set: &UniqueKeySet, re: &Regex, path: &str) -> Option<String> {
    let mut parts = path.rsplit(['/', '\\']);
    let mut name = parts.next().unwrap_or(path);
    if set.tool == "prisma" && name == "migration.sql" {
        name = parts.next()?;
    }
    let raw = re.captures(name)?.get(1)?.as_str();
    Some(match set.compare {
        Compare::Numeric => raw
            .parse::<u128>()
            .map_or_else(|_| raw.to_owned(), |n| n.to_string()),
        Compare::String => raw.to_owned(),
    })
}

/// PURE: the collisions of `set` over the union of `base` and `branch` (the branch wins on a
/// shared path). Empty means clean. An invalid key regex yields no collisions; the config loader
/// rejects it first.
pub fn detect(set: &UniqueKeySet, base: &[FileEntry], branch: &[FileEntry]) -> Vec<Collision> {
    let mut files: BTreeMap<String, &FileEntry> = BTreeMap::new();
    for entry in base.iter().chain(branch) {
        let path = entry.path.replace('\\', "/");
        if set.covers(&path) {
            files.insert(path, entry);
        }
    }
    let collision = |key: String, kind, files: Vec<String>| Collision {
        set: set.name.clone(),
        key,
        kind,
        files,
        recipe: recipe(set),
    };
    if set.kind == Kind::Graph {
        return graph(set, &files);
    }
    let Ok(re) = set.key_regex() else {
        return Vec::new();
    };
    let mut by_key: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in files.keys() {
        if let Some(key) = key_of(set, &re, path) {
            by_key.entry(key).or_default().push(path.clone());
        }
    }
    let mut out = Vec::new();
    if set.kind == Kind::Sequential && set.compare == Compare::Numeric {
        let mut nums: Vec<(u128, &String)> = by_key
            .iter()
            .filter_map(|(k, f)| Some((k.parse().ok()?, &f[0])))
            .collect();
        nums.sort();
        for pair in nums.windows(2) {
            let ((a, fa), (b, fb)) = (pair[0], pair[1]);
            // Report each missing key only when the hole is small enough to list.
            if b > a + 1 && b - a <= 100 {
                for missing in a + 1..b {
                    out.push(collision(
                        missing.to_string(),
                        CollisionKind::Gap,
                        vec![fa.clone(), fb.clone()],
                    ));
                }
            } else if b > a + 1 {
                out.push(collision(
                    format!("{}..{}", a + 1, b - 1),
                    CollisionKind::Gap,
                    vec![fa.clone(), fb.clone()],
                ));
            }
        }
    }
    for (key, paths) in by_key {
        if paths.len() > 1 {
            out.push(collision(key, CollisionKind::DuplicateKey, paths));
        }
    }
    out
}

/// `graph`: more than one head over the revisions found in the files' contents, per app for Django.
fn graph(set: &UniqueKeySet, files: &BTreeMap<String, &FileEntry>) -> Vec<Collision> {
    let contents = files
        .iter()
        .filter_map(|(path, entry)| Some((path.as_str(), entry.content.as_deref()?)));
    let split = if set.tool == "django" {
        django::split_apps(contents)
    } else {
        alembic_heads(contents).into_iter().collect()
    };
    split
        .into_iter()
        .map(|heads| {
            let (keys, paths): (Vec<String>, Vec<&str>) = heads.into_iter().unzip();
            Collision {
                set: set.name.clone(),
                key: keys.join(", "),
                kind: CollisionKind::MultipleHeads,
                files: paths.into_iter().map(str::to_owned).collect(),
                recipe: recipe(set),
            }
        })
        .collect()
}

/// The `(revision, path)` of each head when there is more than one.
fn alembic_heads<'a>(
    files: impl Iterator<Item = (&'a str, &'a str)>,
) -> Option<Vec<(String, &'a str)>> {
    let mut revisions = Vec::new();
    let mut origin: BTreeMap<String, &str> = BTreeMap::new();
    for (path, content) in files {
        if let Some(rev) = alembic::parse(content) {
            origin.insert(rev.id.clone(), path);
            revisions.push(rev);
        }
    }
    let heads = alembic::heads(&revisions);
    (heads.len() > 1).then(|| {
        heads
            .into_iter()
            .filter_map(|h| origin.get(&h).map(|path| (h, *path)))
            .collect()
    })
}
