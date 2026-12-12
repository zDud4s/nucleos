//! Large text/bytes kept as files next to the database instead of inside it (spec G6).
//!
//! A blob lives at `<data>/blobs/<ns>/<id>.<kind>.<codec>` (e.g. `blobs/runs/<run id>.stdout.raw`);
//! `kind` keeps the stdout and stderr of one run apart. The string a caller stores in a column is
//! the *ref*: `<ns>/<id>.<kind>.<codec>`. The codec is part of the name so a compressed codec can
//! be added later while files written under `raw` stay readable.
//!
//! Order of writes is the caller's contract: write the file FIRST, then the row that holds the ref.
//! A crash in between leaves a file with no row; [`BlobStore::sweep_orphans`] removes those once
//! they are older than a grace age (a file always exists before its row does). This module knows no
//! table: "is this ref referenced?" is answered by the caller.
//!
//! Refs and every part of them are validated against a tiny alphabet (no dots, slashes or
//! separators inside a part), and paths are rebuilt from the parsed parts, so a ref read back from
//! a column cannot walk out of the blobs directory.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Values at or above this many bytes are worth moving out of the row into a blob.
pub const BLOB_THRESHOLD_BYTES: usize = 4 * 1024;

/// Directory under the data dir that holds every namespace.
const ROOT_DIR: &str = "blobs";
/// Suffix of a file still being written (never a valid ref).
const TEMP_SUFFIX: &str = ".tmp";
const MAX_PART_LEN: usize = 96;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// How the bytes in a file are encoded. Only `Raw` exists today; the name is in the ref so a
/// compressed codec (zstd needs the owner's approval as a new dependency) can be added later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Raw,
}

impl Codec {
    fn ext(self) -> &'static str {
        match self {
            Codec::Raw => "raw",
        }
    }
    fn from_ext(ext: &str) -> Option<Self> {
        match ext {
            "raw" => Some(Codec::Raw),
            _ => None,
        }
    }
}

/// What one sweep batch did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Blob files looked at in this batch.
    pub scanned: usize,
    /// Orphans removed.
    pub deleted: usize,
    /// Files skipped because they are younger than the grace age.
    pub kept_young: usize,
    /// Files skipped because the caller says a row references them.
    pub kept_referenced: usize,
    /// Leftover temp files (older than the grace age) removed.
    pub temp_removed: usize,
    /// Pass this as `after` to the next call; `None` means the namespace is finished.
    pub next_after: Option<String>,
}

/// A parsed, validated ref.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Parsed<'a> {
    ns: &'a str,
    id: &'a str,
    kind: &'a str,
    codec: Codec,
}

fn valid_part(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_PART_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn parse_ref(r: &str) -> io::Result<Parsed<'_>> {
    let (ns, file) = r
        .split_once('/')
        .ok_or_else(|| bad("blob ref: no namespace"))?;
    let mut it = file.split('.');
    let (id, kind, ext) = (it.next(), it.next(), it.next());
    match (id, kind, ext, it.next()) {
        (Some(id), Some(kind), Some(ext), None)
            if valid_part(ns) && valid_part(id) && valid_part(kind) =>
        {
            let codec = Codec::from_ext(ext).ok_or_else(|| bad("blob ref: unknown codec"))?;
            Ok(Parsed {
                ns,
                id,
                kind,
                codec,
            })
        }
        _ => Err(bad("blob ref: malformed")),
    }
}

/// The blob directory of one data dir.
#[derive(Debug, Clone)]
pub struct BlobStore {
    root: PathBuf,
}

impl BlobStore {
    /// `data_dir` is the app data dir; blobs go under `<data_dir>/blobs`. Creates nothing yet.
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join(ROOT_DIR),
        }
    }

    fn path_of(&self, p: &Parsed<'_>) -> PathBuf {
        self.root
            .join(p.ns)
            .join(format!("{}.{}.{}", p.id, p.kind, p.codec.ext()))
    }

    /// Writes `bytes` (temp file, fsync, atomic rename) and returns the ref to store in a column.
    /// Writing the same `(ns, id, kind)` again replaces the file. Call this BEFORE updating the row.
    pub fn write(&self, ns: &str, id: &str, kind: &str, bytes: &[u8]) -> io::Result<String> {
        let r = format!("{ns}/{id}.{kind}.{}", Codec::Raw.ext());
        let parsed = parse_ref(&r)?;
        let dest = self.path_of(&parsed);
        let dir = dest.parent().expect("blob path has a parent");
        fs::create_dir_all(dir)?;
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(
            "{}.{}.{}.{}-{seq}{TEMP_SUFFIX}",
            parsed.id,
            parsed.kind,
            parsed.codec.ext(),
            std::process::id()
        ));
        let result = (|| {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&tmp, &dest)?;
            sync_dir(dir);
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.map(|()| r)
    }

    /// Reads the bytes behind a ref. A malformed ref is `InvalidInput`; a missing file `NotFound`.
    pub fn read(&self, blob_ref: &str) -> io::Result<Vec<u8>> {
        let parsed = parse_ref(blob_ref)?;
        match parsed.codec {
            Codec::Raw => fs::read(self.path_of(&parsed)),
        }
    }

    /// Removes the file behind a ref. `Ok(false)` when it was already gone.
    pub fn delete(&self, blob_ref: &str) -> io::Result<bool> {
        let parsed = parse_ref(blob_ref)?;
        match fs::remove_file(self.path_of(&parsed)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// One batch of the orphan sweep over namespace `ns`.
    ///
    /// Looks at up to `batch` files sorted by name, starting after `after` (a previous
    /// `next_after`). A file younger than `grace` is never touched. For the older ones,
    /// `referenced` gets the batch's refs and returns the subset some row still holds; the rest are
    /// deleted. If `referenced` fails nothing is deleted and the error is returned. Leftover temp
    /// files older than `grace` are removed without asking. A missing namespace is an empty one.
    pub fn sweep_orphans<F>(
        &self,
        ns: &str,
        grace: Duration,
        batch: usize,
        after: Option<&str>,
        referenced: F,
    ) -> io::Result<SweepReport>
    where
        F: FnOnce(&[String]) -> io::Result<HashSet<String>>,
    {
        if !valid_part(ns) {
            return Err(bad("blob namespace: invalid"));
        }
        let dir = self.root.join(ns);
        let mut names = Vec::new();
        match fs::read_dir(&dir) {
            Ok(rd) => {
                for e in rd {
                    if let Ok(name) = e?.file_name().into_string() {
                        names.push(name);
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        names.sort();
        let mut report = SweepReport::default();
        let rest: Vec<String> = names
            .into_iter()
            .filter(|n| after.is_none_or(|a| n.as_str() > a))
            .collect();
        let batch = batch.max(1);
        let taken: Vec<&String> = rest.iter().take(batch).collect();
        if rest.len() > batch {
            report.next_after = taken.last().map(|s| (*s).clone());
        }
        let now = SystemTime::now();
        let mut candidates: Vec<String> = Vec::new();
        for name in taken {
            report.scanned += 1;
            let path = dir.join(name);
            let old = fs::metadata(&path)
                .and_then(|m| m.modified())
                .map(|t| now.duration_since(t).unwrap_or(Duration::ZERO) >= grace)
                .unwrap_or(false);
            if !old {
                report.kept_young += 1;
            } else if name.ends_with(TEMP_SUFFIX) {
                if fs::remove_file(&path).is_ok() {
                    report.temp_removed += 1;
                }
            } else {
                let r = format!("{ns}/{name}");
                if parse_ref(&r).is_ok() {
                    candidates.push(r);
                }
            }
        }
        if candidates.is_empty() {
            return Ok(report);
        }
        let held = referenced(&candidates)?;
        for r in candidates {
            if held.contains(&r) {
                report.kept_referenced += 1;
            } else if self.delete(&r)? {
                report.deleted += 1;
            }
        }
        Ok(report)
    }
}

/// Makes the rename durable where the platform allows it; best effort.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, BlobStore) {
        let d = tempfile::tempdir().unwrap();
        let s = BlobStore::new(d.path());
        (d, s)
    }

    fn age(path: &Path, secs: u64) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    fn none_ref(_: &[String]) -> io::Result<HashSet<String>> {
        Ok(HashSet::new())
    }

    #[test]
    fn round_trip_and_kinds_do_not_collide() {
        let (_d, s) = store();
        let a = s.write("runs", "r1", "stdout", b"out").unwrap();
        let b = s.write("runs", "r1", "stderr", b"err").unwrap();
        assert_eq!(a, "runs/r1.stdout.raw");
        assert_ne!(a, b);
        assert_eq!(s.read(&a).unwrap(), b"out");
        assert_eq!(s.read(&b).unwrap(), b"err");
        // Rewrite replaces.
        s.write("runs", "r1", "stdout", b"new").unwrap();
        assert_eq!(s.read(&a).unwrap(), b"new");
        assert!(s.delete(&a).unwrap());
        assert!(!s.delete(&a).unwrap());
        assert_eq!(s.read(&a).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn write_leaves_no_temp_file() {
        let (d, s) = store();
        s.write("runs", "r1", "stdout", &[7u8; BLOB_THRESHOLD_BYTES])
            .unwrap();
        let names: Vec<_> = fs::read_dir(d.path().join("blobs/runs"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["r1.stdout.raw".to_string()]);
    }

    #[test]
    fn bad_refs_and_ids_are_rejected() {
        let (_d, s) = store();
        for r in [
            "",
            "runs",
            "../x/a.stdout.raw",
            "runs/../a.stdout.raw",
            "runs/a/b.stdout.raw",
            "runs\\a.stdout.raw",
            "runs/a.stdout",
            "runs/a.stdout.zzz",
            "runs/a.stdout.raw.raw",
            "runs/.stdout.raw",
            "runs/a.stdout.raw.tmp",
            "/etc/passwd",
            "C:/x/a.stdout.raw",
            "runs/a b.stdout.raw",
        ] {
            assert_eq!(
                s.read(r).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{r:?}"
            );
            assert!(s.delete(r).is_err(), "{r:?}");
        }
        for (ns, id, kind) in [
            ("runs", "../x", "stdout"),
            ("runs", "a.b", "stdout"),
            ("runs", "a/b", "stdout"),
            ("..", "a", "stdout"),
            ("runs", "a", "std.out"),
            ("runs", "", "stdout"),
        ] {
            assert!(s.write(ns, id, kind, b"x").is_err(), "{ns} {id} {kind}");
        }
        assert!(
            s.sweep_orphans("../x", Duration::ZERO, 10, None, none_ref)
                .is_err()
        );
    }

    #[test]
    fn crash_between_file_and_row_orphan_is_swept_after_grace() {
        let (d, s) = store();
        let orphan = s.write("runs", "orphan", "stdout", b"o").unwrap();
        let kept = s.write("runs", "kept", "stdout", b"k").unwrap();
        let held: HashSet<String> = [kept.clone()].into();

        // Inside the grace age nothing goes, referenced or not.
        let r = s
            .sweep_orphans("runs", Duration::from_secs(3600), 100, None, |_| {
                panic!("asked")
            })
            .unwrap();
        assert_eq!((r.scanned, r.kept_young, r.deleted), (2, 2, 0));

        // Past the grace age the orphan goes and the referenced file stays.
        age(&d.path().join("blobs/runs/orphan.stdout.raw"), 7200);
        age(&d.path().join("blobs/runs/kept.stdout.raw"), 7200);
        let r = s
            .sweep_orphans("runs", Duration::from_secs(3600), 100, None, |refs| {
                Ok(refs.iter().filter(|x| held.contains(*x)).cloned().collect())
            })
            .unwrap();
        assert_eq!((r.deleted, r.kept_referenced, r.next_after), (1, 1, None));
        assert!(s.read(&orphan).is_err());
        assert_eq!(s.read(&kept).unwrap(), b"k");
    }

    #[test]
    fn leftover_temp_file_is_removed_only_after_grace() {
        let (d, s) = store();
        s.write("runs", "r1", "stdout", b"x").unwrap();
        let tmp = d.path().join("blobs/runs/r2.stdout.raw.99-0.tmp");
        fs::write(&tmp, b"half").unwrap();
        let r = s
            .sweep_orphans("runs", Duration::from_secs(3600), 100, None, none_ref)
            .unwrap();
        assert_eq!((r.temp_removed, r.kept_young), (0, 2));
        assert!(tmp.exists());
        age(&tmp, 7200);
        let r = s
            .sweep_orphans("runs", Duration::from_secs(3600), 100, None, none_ref)
            .unwrap();
        assert_eq!(r.temp_removed, 1);
        assert!(!tmp.exists());
        assert!(s.read("runs/r1.stdout.raw").is_ok());
    }

    #[test]
    fn sweep_is_batched_with_a_cursor_and_survives_a_failing_oracle() {
        let (_d, s) = store();
        for i in 0..5 {
            s.write("runs", &format!("r{i}"), "stdout", b"x").unwrap();
        }
        // Oracle failure deletes nothing.
        assert!(
            s.sweep_orphans("runs", Duration::ZERO, 10, None, |_| Err(io::Error::other(
                "db"
            )))
            .is_err()
        );
        assert!(s.read("runs/r0.stdout.raw").is_ok());
        let held: HashSet<String> = ["runs/r0.stdout.raw".to_string()].into();
        let (mut after, mut deleted) = (None, 0);
        let mut calls = 0;
        loop {
            let r = s
                .sweep_orphans("runs", Duration::ZERO, 2, after.as_deref(), |refs| {
                    Ok(refs.iter().filter(|x| held.contains(*x)).cloned().collect())
                })
                .unwrap();
            deleted += r.deleted;
            calls += 1;
            after = r.next_after;
            if after.is_none() {
                break;
            }
        }
        assert_eq!((calls, deleted), (3, 4));
        assert!(s.read("runs/r0.stdout.raw").is_ok());
        // Missing namespace is empty.
        let r = s
            .sweep_orphans("nope", Duration::ZERO, 2, None, none_ref)
            .unwrap();
        assert_eq!(r, SweepReport::default());
    }
}
