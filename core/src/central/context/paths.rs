//! Path safety for the replicated state-dir files (invariant I9). A relative path that arrives from
//! another machine, or is read off the disk, is checked here before anything is read, written or
//! stored: it must stay under one of `SYNCED_DIRS` and must be a name every OS accepts.

use std::fmt;
use std::path::{Path, PathBuf};

use super::files::SYNCED_DIRS;

/// Why a relative path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRefusal {
    /// The first segment is not one of `SYNCED_DIRS`.
    BadFirstSegment,
    /// An empty, `.` or `..` segment.
    Traversal,
    /// A leading `/`.
    Absolute,
    /// A drive letter prefix (`C:`).
    Drive,
    /// A UNC prefix (`//server` or `\\server`).
    Unc,
    /// A `:` anywhere (an NTFS alternate data stream).
    StreamColon,
    /// A Windows reserved device name (`NUL`, `COM1`, ...), with or without an extension.
    ReservedName,
    /// A segment ending in `.` or a space (Windows strips them, so it names another file).
    TrailingDotOrSpace,
    /// An existing component of the target is a symlink or junction.
    Symlink,
    /// The joined path does not stay under the state dir.
    Escapes,
}

impl fmt::Display for PathRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadFirstSegment => "first segment is not a synced directory",
            Self::Traversal => "empty, `.` or `..` segment",
            Self::Absolute => "absolute path",
            Self::Drive => "drive letter",
            Self::Unc => "UNC prefix",
            Self::StreamColon => "`:` in path",
            Self::ReservedName => "reserved device name",
            Self::TrailingDotOrSpace => "segment ends in a dot or a space",
            Self::Symlink => "symlink or junction in path",
            Self::Escapes => "path escapes the state dir",
        })
    }
}

impl std::error::Error for PathRefusal {}

const RESERVED: &[&str] = &["CON", "PRN", "AUX", "NUL"];

fn is_reserved(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment).to_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return true;
    }
    ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
    })
}

/// The normalized (`/`-separated) form of `raw`, or why it is refused.
pub fn safe_rel_path(raw: &str) -> Result<String, PathRefusal> {
    let rel = raw.replace('\\', "/");
    if rel.starts_with("//") {
        return Err(PathRefusal::Unc);
    }
    if rel.starts_with('/') {
        return Err(PathRefusal::Absolute);
    }
    let bytes = rel.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathRefusal::Drive);
    }
    if rel.contains(':') {
        return Err(PathRefusal::StreamColon);
    }
    let segments: Vec<&str> = rel.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return Err(PathRefusal::Traversal);
    }
    if !SYNCED_DIRS.contains(&segments[0]) {
        return Err(PathRefusal::BadFirstSegment);
    }
    for segment in &segments {
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(PathRefusal::TrailingDotOrSpace);
        }
        if is_reserved(segment) {
            return Err(PathRefusal::ReservedName);
        }
    }
    Ok(rel)
}

/// True for a symlink, and on Windows for a junction or any other reparse point.
pub fn is_link(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

/// `rel` joined under `state_dir`, refused when `rel` is unsafe, when any existing component from
/// `state_dir` down is a symlink or junction, or when the result leaves `state_dir`.
pub fn safe_join(state_dir: &Path, rel: &str) -> Result<PathBuf, PathRefusal> {
    let rel = safe_rel_path(rel)?;
    let mut path = state_dir.to_path_buf();
    let mut checking = true;
    for segment in rel.split('/') {
        path.push(segment);
        if !checking {
            continue;
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if is_link(&meta) => return Err(PathRefusal::Symlink),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => checking = false,
            Err(_) => return Err(PathRefusal::Escapes),
        }
    }
    if !path.starts_with(state_dir) {
        return Err(PathRefusal::Escapes);
    }
    Ok(path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_dotdot_path_is_refused() {
        assert_eq!(safe_rel_path("plans/../x"), Err(PathRefusal::Traversal));
        assert_eq!(safe_rel_path("plans/./x"), Err(PathRefusal::Traversal));
        assert_eq!(safe_rel_path("plans//x"), Err(PathRefusal::Traversal));
        assert_eq!(safe_rel_path("../plans/x"), Err(PathRefusal::Traversal));
    }

    #[test]
    fn an_absolute_path_is_refused() {
        assert_eq!(safe_rel_path("/plans/a.md"), Err(PathRefusal::Absolute));
    }

    #[test]
    fn a_drive_letter_path_is_refused() {
        assert_eq!(safe_rel_path("C:/plans/a.md"), Err(PathRefusal::Drive));
        assert_eq!(safe_rel_path("c:plans"), Err(PathRefusal::Drive));
    }

    #[test]
    fn a_unc_path_is_refused() {
        assert_eq!(
            safe_rel_path("\\\\srv\\share\\plans"),
            Err(PathRefusal::Unc)
        );
        assert_eq!(safe_rel_path("//srv/share"), Err(PathRefusal::Unc));
    }

    #[test]
    fn a_colon_ads_path_is_refused() {
        assert_eq!(
            safe_rel_path("plans/a.md:evil"),
            Err(PathRefusal::StreamColon)
        );
    }

    #[test]
    fn a_windows_reserved_name_is_refused() {
        for bad in ["plans/NUL.md", "specs/com1", "plans/lpt9.txt", "plans/Aux"] {
            assert_eq!(safe_rel_path(bad), Err(PathRefusal::ReservedName), "{bad}");
        }
        assert!(safe_rel_path("plans/com10.md").is_ok());
        assert!(safe_rel_path("plans/nullable.md").is_ok());
    }

    #[test]
    fn a_trailing_dot_or_space_is_refused() {
        assert_eq!(
            safe_rel_path("plans/a."),
            Err(PathRefusal::TrailingDotOrSpace)
        );
        assert_eq!(
            safe_rel_path("plans/a "),
            Err(PathRefusal::TrailingDotOrSpace)
        );
    }

    #[test]
    fn a_first_segment_outside_synced_dirs_is_refused() {
        for bad in ["memory.md", "trees/x", ".claude/x"] {
            assert_eq!(
                safe_rel_path(bad),
                Err(PathRefusal::BadFirstSegment),
                "{bad}"
            );
        }
    }

    #[test]
    fn backslash_separators_are_normalized_before_the_check() {
        assert_eq!(safe_rel_path("plans\\..\\x"), Err(PathRefusal::Traversal));
        assert_eq!(safe_rel_path("plans\\a.md"), Ok("plans/a.md".to_owned()));
    }

    /// A directory link `link` -> `target` (a junction on Windows, which needs no privilege).
    pub(crate) fn link_dir(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            // `mklink` reads a `/` in a path as a switch, so both paths get backslashes.
            let win = |p: &Path| std::path::PathBuf::from(p.to_string_lossy().replace('/', "\\"));
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(win(link))
                .arg(win(target))
                .output()
                .unwrap()
                .status;
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn a_symlink_or_junction_component_is_refused_on_write() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(state.join("plans")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        link_dir(&outside, &state.join("plans").join("link"));

        assert_eq!(
            safe_join(&state, "plans/link/a.md"),
            Err(PathRefusal::Symlink)
        );
        let ok = safe_join(&state, "plans/new/a.md").unwrap();
        assert!(ok.starts_with(&state));
        std::fs::remove_dir_all(state.join("plans").join("link")).ok();
        std::fs::remove_dir(state.join("plans").join("link")).ok();
        std::fs::remove_dir_all(state.join("plans")).unwrap();
        link_dir(&outside, &state.join("plans"));
        assert_eq!(safe_join(&state, "plans/a.md"), Err(PathRefusal::Symlink));
    }
}
