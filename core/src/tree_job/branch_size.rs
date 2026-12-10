//! Measuring the disk a branch's target directory takes.

use std::path::Path as FsPath;

/// The bytes of the regular files under `root`. A `root` that is itself a symlink or a junction (a
/// warm cache linked in as the target dir) is resolved first, so its real size counts. Links met
/// inside the walk are not followed: they would double count, or loop.
pub(super) fn dir_size_bytes(root: &FsPath) -> u64 {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut total = 0;
    let mut pending = vec![root];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // `DirEntry::file_type` does not follow links: a nested link is neither dir nor file.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Links `link` to the directory `target`: a symlink on Unix, a junction on Windows (it needs no
    /// privilege, unlike a symlink). False when the platform refused.
    fn link_dir(target: &FsPath, link: &FsPath) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        }
    }

    fn filled(dir: &FsPath, bytes: usize) {
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.bin"), vec![0u8; bytes]).unwrap();
        std::fs::write(dir.join("sub").join("b.bin"), vec![0u8; bytes]).unwrap();
    }

    #[test]
    fn a_plain_directory_sums_every_file_below_it() {
        let tmp = tempfile::tempdir().unwrap();
        filled(tmp.path(), 1000);

        assert_eq!(dir_size_bytes(tmp.path()), 2000);
    }

    #[test]
    fn a_target_dir_that_is_itself_a_link_counts_its_real_size() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        filled(&real, 1000);
        let link = tmp.path().join("target");
        assert!(link_dir(&real, &link), "could not create the link");

        assert_eq!(dir_size_bytes(&link), 2000);
    }

    #[test]
    fn a_link_nested_in_the_walk_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        filled(&root, 1000);
        // A cycle back to the root, and a link to a big directory elsewhere.
        assert!(
            link_dir(&root, &root.join("loop")),
            "could not create the link"
        );
        let elsewhere = tmp.path().join("elsewhere");
        filled(&elsewhere, 5000);
        assert!(
            link_dir(&elsewhere, &root.join("cache")),
            "could not create the link"
        );

        assert_eq!(dir_size_bytes(&root), 2000);
    }

    #[test]
    fn a_missing_directory_measures_zero() {
        let tmp = tempfile::tempdir().unwrap();

        assert_eq!(dir_size_bytes(&tmp.path().join("absent")), 0);
    }
}
