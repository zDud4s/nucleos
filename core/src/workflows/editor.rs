//! The editor's disk half (spec `2026-11-25-editor-visual-de-workflows-design`): read a bundle's
//! graph as filed, check a draft, and save graph and bodies together.
//!
//! Writes only the project's own copy of a workflow. Which folder that is — never the library,
//! never an adopted folder — is the caller's to decide; what is held here is that nothing is read
//! or written outside the folder given, neither through a path nor through a link.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::Serialize;

use super::graph::{self, GRAPH_FILE, Graph, Problem};

const BUNDLE_FILE: &str = "bundle.yaml";
const TEMP_SUFFIX: &str = ".nucleos-tmp";
const MAX_BODY_PATH: usize = 240;
const MAX_BODY_BYTES: usize = 256 * 1024;
const HEADER: &str = "# Written by NucleOS. Comments added by hand are lost on the next save.\n";

/// A bundle's graph as filed, with what the editor needs beside it.
#[derive(Debug, Serialize)]
pub struct Source {
    /// Covers `graph.yaml` and every body the graph references; [`save`] wants it back.
    pub revision: String,
    pub graph: Graph,
    /// The text of every referenced body that exists. An absent file has no key.
    pub bodies: BTreeMap<String, String>,
    pub problems: Vec<Problem>,
}

#[derive(Debug)]
pub enum EditError {
    /// `graph.yaml` on disk does not deserialize, in the parser's own words.
    BadYaml(String),
    /// A sent graph does not deserialize. Raised by whoever receives it.
    BadGraph,
    BadBodyPath(String),
    BodyTooLarge(String),
    /// The files changed since the revision was read.
    Conflict {
        current: String,
    },
    Invalid(Vec<Problem>),
    Io(String),
}

/// Read the graph without refusing an invalid one: a workflow broken by hand has to be openable to
/// be repaired.
pub fn read_source(dir: &Path) -> Result<Source, EditError> {
    refuse_linked_dir(dir)?;
    let filed = read_graph_file(dir)?;
    let graph = parse_unchecked(filed.as_deref()).map_err(EditError::BadYaml)?;
    // Read once: the revision has to describe the very bytes that are returned.
    let read = read_bodies(dir, &graph)?;
    let revision = digest(filed.as_deref(), &read);
    let bodies = read
        .into_iter()
        .filter_map(|(path, bytes)| Some((path, String::from_utf8_lossy(&bytes?).into_owned())))
        .collect();
    let problems = graph::validate(&graph);
    Ok(Source {
        revision,
        graph,
        bodies,
        problems,
    })
}

/// The digest of `graph.yaml` plus every body `graph` references, absent files included as such.
pub fn revision_of(dir: &Path, graph: &Graph) -> Result<String, EditError> {
    let filed = read_graph_file(dir)?;
    Ok(digest(filed.as_deref(), &read_bodies(dir, graph)?))
}

/// Whether `rel` names a file a body may be: forward slashes, inside the bundle, and not one of the
/// bundle's own two files under any spelling Windows would accept for them.
pub fn body_path_ok(rel: &str) -> bool {
    // The first component, not the whole path: `graph.yaml/x` would make a folder of that name.
    let first = rel.split('/').next().unwrap_or_default();
    !rel.is_empty()
        && rel.chars().count() <= MAX_BODY_PATH
        // `~` is how an 8.3 short name spells another file; `:` is a drive or a stream.
        && !rel.chars().any(|c| {
            c.is_control() || matches!(c, '\\' | ':' | '~' | '<' | '>' | '"' | '|' | '?' | '*')
        })
        && !first.eq_ignore_ascii_case(GRAPH_FILE)
        && !first.eq_ignore_ascii_case(BUNDLE_FILE)
        && !rel.to_ascii_lowercase().ends_with(TEMP_SUFFIX)
        && rel.split('/').all(component_ok)
}

fn component_ok(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_lowercase();
    let numbered_device = stem.len() == 4
        && (stem.starts_with("com") || stem.starts_with("lpt"))
        && stem.ends_with(|c: char| c.is_ascii_digit());
    // A trailing dot or space is dropped by Windows, so it also covers `.` and `..`.
    !part.is_empty()
        && !part.ends_with(['.', ' '])
        && !part.eq_ignore_ascii_case(".git")
        && !matches!(
            stem.as_str(),
            "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
        )
        && !numbered_device
}

/// [`graph::validate`] plus the body paths, which only matter to something that writes them.
pub fn check(graph: &Graph) -> Vec<Problem> {
    let mut problems = graph::validate(graph);
    for node in &graph.nodes {
        if let Some(body) = node.body.as_deref()
            && !body_path_ok(body)
        {
            problems.push(Problem {
                node: (!node.id.trim().is_empty()).then(|| node.id.clone()),
                edge: None,
                message: format!(
                    "`{}` has a body path that is not a file inside the bundle: `{body}`",
                    node.id
                ),
            });
        }
    }
    problems
}

/// Write `graph` and the given body texts, if the files are still at `revision`. Returns the new
/// revision.
///
/// Everything is staged beside its target before anything is replaced, so a failed write changes
/// nothing; `graph.yaml` is renamed last. A body nobody references anymore stays on disk on
/// purpose: deleting a person's file is worse than leaving an orphan.
pub fn save(
    dir: &Path,
    graph: &Graph,
    bodies: &BTreeMap<String, String>,
    revision: &str,
) -> Result<String, EditError> {
    // One save at a time, or two could both pass the revision check.
    static WRITING: Mutex<()> = Mutex::new(());

    let referenced: BTreeSet<&str> = graph
        .nodes
        .iter()
        .filter_map(|node| node.body.as_deref())
        .collect();
    for path in &referenced {
        if !body_path_ok(path) {
            return Err(EditError::BadBodyPath(path.to_string()));
        }
    }
    let mut folded = BTreeSet::new();
    for (path, text) in bodies {
        // Two keys differing only in case are one file on Windows.
        if !referenced.contains(path.as_str()) || !folded.insert(path.to_lowercase()) {
            return Err(EditError::BadBodyPath(path.clone()));
        }
        if text.len() > MAX_BODY_BYTES {
            return Err(EditError::BodyTooLarge(path.clone()));
        }
    }

    let _writing = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    refuse_linked_dir(dir)?;
    let filed = read_graph_file(dir)?;
    // A file that no longer parses references nothing, and is still covered by its own bytes.
    let on_disk = parse_unchecked(filed.as_deref()).unwrap_or_default();
    let current = digest(filed.as_deref(), &read_bodies(dir, &on_disk)?);
    if current != revision {
        return Err(EditError::Conflict { current });
    }

    let problems = check(graph);
    if !problems.is_empty() {
        return Err(EditError::Invalid(problems));
    }

    let yaml = serde_yaml::to_string(graph).map_err(|error| EditError::Io(error.to_string()))?;
    let yaml = format!("{HEADER}{yaml}");
    let mut files: Vec<(&str, &[u8])> = bodies
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_bytes()))
        .collect();
    files.push((GRAPH_FILE, yaml.as_bytes()));

    let mut staged = Vec::new();
    let written = files
        .iter()
        .try_for_each(|(rel, contents)| stage(dir, rel, contents, &mut staged))
        .and_then(|()| commit(&staged));
    if let Err(error) = written {
        for (temp, _) in &staged {
            // Already renamed ones are gone; the error being returned is the one that matters.
            let _ = std::fs::remove_file(temp);
        }
        return Err(error);
    }
    revision_of(dir, graph)
}

fn io(path: &Path, error: std::io::Error) -> EditError {
    EditError::Io(format!("{}: {error}", path.display()))
}

/// What is at `path` itself, links not followed. `None` when nothing is.
fn entry_at(path: &Path) -> Result<Option<std::fs::Metadata>, EditError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io(path, error)),
    }
}

/// A bundle folder that is a symlink or a junction would put every write somewhere else.
fn refuse_linked_dir(dir: &Path) -> Result<(), EditError> {
    match entry_at(dir)? {
        Some(meta) if meta.file_type().is_symlink() => Err(EditError::Io(format!(
            "{} is a link, not the bundle folder",
            dir.display()
        ))),
        _ => Ok(()),
    }
}

fn read_graph_file(dir: &Path) -> Result<Option<Vec<u8>>, EditError> {
    let path = dir.join(GRAPH_FILE);
    match entry_at(&path)? {
        None => Ok(None),
        Some(meta) if meta.is_file() => std::fs::read(&path)
            .map(Some)
            .map_err(|error| io(&path, error)),
        Some(_) => Err(EditError::Io(format!(
            "{} is not a plain file",
            path.display()
        ))),
    }
}

fn parse_unchecked(filed: Option<&[u8]>) -> Result<Graph, String> {
    let Some(bytes) = filed else {
        return Ok(Graph::default());
    };
    serde_yaml::from_slice::<Option<Graph>>(bytes)
        .map(Option::unwrap_or_default)
        .map_err(|error| error.to_string())
}

/// Every distinct valid body path of `graph`, with its bytes when there is a file to read.
fn read_bodies(dir: &Path, graph: &Graph) -> Result<BTreeMap<String, Option<Vec<u8>>>, EditError> {
    let mut found = BTreeMap::new();
    for node in &graph.nodes {
        if let Some(rel) = node.body.as_deref()
            && body_path_ok(rel)
        {
            found.insert(rel.to_string(), read_plain(dir, rel)?);
        }
    }
    Ok(found)
}

/// The bytes at `rel`, reached only through real folders to a real file. Anything else — nothing,
/// a link, a file where a folder should be — reads as absent.
fn read_plain(dir: &Path, rel: &str) -> Result<Option<Vec<u8>>, EditError> {
    let mut path = dir.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let Some(meta) = entry_at(&path)? else {
            return Ok(None);
        };
        let plain = if parts.peek().is_some() {
            meta.is_dir()
        } else {
            meta.is_file()
        };
        if !plain {
            return Ok(None);
        }
    }
    std::fs::read(&path)
        .map(Some)
        .map_err(|error| io(&path, error))
}

fn digest(filed: Option<&[u8]>, bodies: &BTreeMap<String, Option<Vec<u8>>>) -> String {
    let hash = |bytes: Option<&[u8]>| bytes.map_or_else(|| "absent".to_string(), super::hash_of);
    let mut files = BTreeMap::new();
    files.insert(GRAPH_FILE.to_string(), hash(filed));
    for (path, bytes) in bodies {
        files.insert(path.clone(), hash(bytes.as_deref()));
    }
    super::digest_of(&files)
}

/// Write `contents` to a temporary sibling of `rel`'s target and record the pair.
fn stage(
    dir: &Path,
    rel: &str,
    contents: &[u8],
    staged: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), EditError> {
    let mut target = dir.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        target.push(part);
        if parts.peek().is_none() {
            break;
        }
        // One level at a time, so that no link is ever walked through.
        match entry_at(&target)? {
            Some(meta) if meta.is_dir() => {}
            Some(_) => {
                return Err(EditError::Io(format!(
                    "{} is not a folder",
                    target.display()
                )));
            }
            None => std::fs::create_dir(&target).map_err(|error| io(&target, error))?,
        }
    }

    let mut temp = target.clone().into_os_string();
    temp.push(TEMP_SUFFIX);
    let temp = PathBuf::from(temp);
    // A leftover, or something planted under the name: removed, never opened and followed.
    if entry_at(&temp)?.is_some() {
        std::fs::remove_file(&temp).map_err(|error| io(&temp, error))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| io(&temp, error))?;
    staged.push((temp.clone(), target));
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|error| io(&temp, error))
}

/// Rename the staged files over their targets, in the order they were staged.
fn commit(staged: &[(PathBuf, PathBuf)]) -> Result<(), EditError> {
    // All targets are looked at before the first rename, so a bad one changes nothing.
    for (_, target) in staged {
        if entry_at(target)?.is_some_and(|meta| !meta.is_file()) {
            return Err(EditError::Io(format!(
                "{} is not a plain file",
                target.display()
            )));
        }
    }
    for (temp, target) in staged {
        std::fs::rename(temp, target).map_err(|error| io(target, error))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN_THEN_BUILD: &str = r#"
nodes:
  - id: plan
    type: agent
    body: nodes/plan.md
  - id: build
    type: command
    command: make
edges:
  - from: plan
    to: build
"#;

    const BUILD_ONLY: &str = r#"
nodes:
  - id: build
    type: command
    command: make
"#;

    fn graph_of(yaml: &str) -> Graph {
        serde_yaml::from_str(yaml).expect("the fixture deserializes")
    }

    fn put(dir: &Path, rel: &str, contents: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("the folder");
        std::fs::write(path, contents).expect("the file");
    }

    fn text(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(dir.join(rel)).expect("the file reads")
    }

    fn bundle() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("a folder");
        put(dir.path(), GRAPH_FILE, PLAN_THEN_BUILD);
        put(dir.path(), "nodes/plan.md", "think");
        dir
    }

    fn bodies(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(path, body)| (path.to_string(), body.to_string()))
            .collect()
    }

    fn revision(dir: &Path) -> String {
        read_source(dir).expect("the bundle reads").revision
    }

    fn temp_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .expect("the folder lists")
            .filter_map(Result::ok)
            .map(|entry| {
                if entry.path().is_dir() {
                    temp_files(&entry.path())
                } else {
                    usize::from(entry.file_name().to_string_lossy().ends_with(TEMP_SUFFIX))
                }
            })
            .sum()
    }

    #[test]
    fn revision_changes_when_the_graph_or_a_referenced_body_changes() {
        let dir = bundle();
        let first = revision(dir.path());
        assert_eq!(first, revision(dir.path()));

        put(dir.path(), "nodes/plan.md", "think harder");
        let second = revision(dir.path());
        assert_ne!(first, second);

        put(dir.path(), GRAPH_FILE, BUILD_ONLY);
        assert_ne!(second, revision(dir.path()));
    }

    #[test]
    fn a_missing_graph_file_reads_as_the_empty_graph() {
        let dir = tempfile::tempdir().expect("a folder");
        let source = read_source(dir.path()).expect("reads");
        assert_eq!(source.graph, Graph::default());
        assert!(source.bodies.is_empty());
        assert!(source.problems.is_empty());
        assert!(source.revision.starts_with("sha256:"));
    }

    #[test]
    fn source_returns_the_file_as_filed_with_its_bodies() {
        let dir = bundle();
        let source = read_source(dir.path()).expect("reads");
        assert_eq!(source.graph, graph_of(PLAN_THEN_BUILD));
        assert_eq!(source.bodies, bodies(&[("nodes/plan.md", "think")]));
        assert!(source.problems.is_empty());

        put(
            dir.path(),
            GRAPH_FILE,
            "nodes:\n  - id: build\n    type: command\n",
        );
        let broken = read_source(dir.path()).expect("an invalid graph still opens");
        assert_eq!(broken.graph.nodes.len(), 1);
        assert_eq!(broken.problems.len(), 1);
    }

    #[test]
    fn a_body_path_that_leaves_the_bundle_is_refused() {
        for path in [
            "",
            "..",
            "../x.md",
            "nodes/../../x.md",
            "/etc/x.md",
            "nodes\\x.md",
            "C:/x.md",
            "graph.yaml",
            "GRAPH.YAML",
            "bundle.yaml",
            "graph.yaml/x.md",
            "Bundle.yaml/x.md",
            "graph.yaml.",
            "GRAPH~1.YAM",
            ".git/config",
            "nodes/CON",
            "nodes/com1.md",
            "nodes/x.md.nucleos-tmp",
        ] {
            assert!(!body_path_ok(path), "`{path}` was accepted");
        }
        assert!(body_path_ok("nodes/plan.md"));

        let dir = bundle();
        let mut graph = graph_of(PLAN_THEN_BUILD);
        graph.nodes[0].body = Some("../out.md".to_string());
        let before = revision(dir.path());
        let refused = save(dir.path(), &graph, &bodies(&[("../out.md", "x")]), &before);
        assert!(matches!(refused, Err(EditError::BadBodyPath(_))));
        assert_eq!(text(dir.path(), GRAPH_FILE), PLAN_THEN_BUILD);
    }

    #[test]
    fn check_reports_a_body_path_problem_on_its_node() {
        let mut graph = graph_of(PLAN_THEN_BUILD);
        assert!(check(&graph).is_empty());
        graph.nodes[0].body = Some("../out.md".to_string());
        let problems = check(&graph);
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].node.as_deref(), Some("plan"));
        assert_eq!(problems[0].edge, None);
    }

    #[test]
    fn save_writes_graph_and_bodies_and_returns_the_new_revision() {
        let dir = tempfile::tempdir().expect("a folder");
        let graph = graph_of(PLAN_THEN_BUILD);
        let saved = save(
            dir.path(),
            &graph,
            &bodies(&[("nodes/plan.md", "think")]),
            &revision(dir.path()),
        )
        .expect("saves");

        let source = read_source(dir.path()).expect("reads");
        assert_eq!(source.revision, saved);
        assert_eq!(source.graph, graph);
        assert_eq!(text(dir.path(), "nodes/plan.md"), "think");
        assert_eq!(temp_files(dir.path()), 0);
    }

    #[test]
    fn save_with_a_stale_revision_writes_nothing() {
        let dir = bundle();
        let stale = revision(dir.path());
        put(dir.path(), "nodes/plan.md", "edited elsewhere");

        let refused = save(dir.path(), &graph_of(BUILD_ONLY), &BTreeMap::new(), &stale);
        match refused {
            Err(EditError::Conflict { current }) => assert_eq!(current, revision(dir.path())),
            other => panic!("expected a conflict, got {other:?}"),
        }
        assert_eq!(text(dir.path(), GRAPH_FILE), PLAN_THEN_BUILD);
        assert_eq!(text(dir.path(), "nodes/plan.md"), "edited elsewhere");
    }

    #[test]
    fn save_leaves_a_body_nobody_references_anymore() {
        let dir = bundle();
        save(
            dir.path(),
            &graph_of(BUILD_ONLY),
            &BTreeMap::new(),
            &revision(dir.path()),
        )
        .expect("saves");
        assert_eq!(text(dir.path(), "nodes/plan.md"), "think");
    }

    #[test]
    fn a_failed_staging_leaves_the_old_files_and_no_temp_files() {
        let dir = tempfile::tempdir().expect("a folder");
        put(dir.path(), GRAPH_FILE, BUILD_ONLY);
        put(dir.path(), "nodes", "a file where a folder is wanted");
        let graph = graph_of(
            "nodes:\n  - id: a\n    type: agent\n    body: a.md\n  - id: x\n    type: agent\n    body: nodes/x.md\n",
        );

        // `a.md` stages first, so there is a temporary file to clean up.
        let refused = save(
            dir.path(),
            &graph,
            &bodies(&[("a.md", "a"), ("nodes/x.md", "x")]),
            &revision(dir.path()),
        );
        assert!(matches!(refused, Err(EditError::Io(_))), "{refused:?}");
        assert_eq!(text(dir.path(), GRAPH_FILE), BUILD_ONLY);
        assert!(!dir.path().join("a.md").exists());
        assert_eq!(temp_files(dir.path()), 0);
    }
}
