//! One repository per assistant chat per project (sandbox plan D4/D13, Phase 2d).
//!
//! A project chat works in `<root>/<project>/<chat>`, a unit repo made on demand at the first
//! turn that needs it. The chat's config dir and transcripts live elsewhere
//! (`unit_config::chat_config_dir`), so closing an idle repo loses no conversation: the next turn
//! makes the repo again and the transcripts are still where they were.
//!
//! Two limits from the settings (`config::SandboxLimits`): at most `pool_size` repos exist at
//! once (the least recently used is closed to make room), and a repo unused for `chat_idle_days`
//! is closed by [`ChatRepos::expire_idle`].

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::Profile;
use super::repo::create_unit_repo;
use crate::config::SandboxLimits;

/// Inside the repo's `.git`: its modification time is the chat's last use.
const USED_MARKER: &str = "nucleos-chat-used";

/// The chat repos under one root.
#[derive(Debug, Clone)]
pub struct ChatRepos {
    root: PathBuf,
    limits: SandboxLimits,
}

/// The sanitized, hashed folder name of any id. The unit-config module owns that key (a hostile id
/// cannot name a path), so the name is taken from where it puts the id's own config dir.
fn key_of(id: &str) -> String {
    crate::engines::unit_config::chat_config_dir(id)
        .parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

impl ChatRepos {
    pub fn new(root: impl Into<PathBuf>, limits: SandboxLimits) -> Self {
        Self {
            root: root.into(),
            limits,
        }
    }

    /// The folder of `chat_id`'s repo in `project`. Pure: nothing is created.
    pub fn repo_dir(&self, project: &str, chat_id: &str) -> PathBuf {
        self.root.join(key_of(project)).join(key_of(chat_id))
    }

    fn is_open(dir: &Path) -> bool {
        dir.join(".git").is_dir()
    }

    fn touch(dir: &Path) -> io::Result<()> {
        std::fs::write(
            dir.join(".git").join(USED_MARKER),
            format!("{:?}", SystemTime::now()),
        )
    }

    fn used_at(dir: &Path) -> SystemTime {
        std::fs::metadata(dir.join(".git").join(USED_MARKER))
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }

    /// Every open repo under the root, with its last use.
    fn open_repos(&self) -> Vec<(PathBuf, SystemTime)> {
        let mut repos = Vec::new();
        let Ok(projects) = std::fs::read_dir(&self.root) else {
            return repos;
        };
        for project in projects.flatten() {
            let Ok(chats) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for chat in chats.flatten() {
                let dir = chat.path();
                if Self::is_open(&dir) {
                    let used = Self::used_at(&dir);
                    repos.push((dir, used));
                }
            }
        }
        repos
    }

    fn close(&self, dir: &Path) -> io::Result<()> {
        // Only a repo this module opened, under its own root, is ever removed.
        if dir.starts_with(&self.root) && dir != self.root && Self::is_open(dir) {
            std::fs::remove_dir_all(dir)?;
        }
        Ok(())
    }

    /// The repo of `chat_id` in `project`, made on demand at `base_sha` and marked as used now.
    /// An open repo is kept as it is: the chat's work in it survives between turns.
    pub async fn ensure(
        &self,
        project: &str,
        chat_id: &str,
        main_objects: &Path,
        base_sha: &str,
        profile: &Profile,
    ) -> io::Result<PathBuf> {
        let dir = self.repo_dir(project, chat_id);
        if Self::is_open(&dir) {
            Self::touch(&dir)?;
            return Ok(dir);
        }
        let mut open = self.open_repos();
        // Room for one more: close the least recently used until the pool has a free place.
        open.sort_by_key(|(_, used)| *used);
        let excess = (open.len() + 1).saturating_sub(self.limits.pool_size);
        for (victim, _) in open.into_iter().take(excess) {
            self.close(&victim)?;
        }
        create_unit_repo(&dir, main_objects, base_sha, profile).await?;
        Self::touch(&dir)?;
        Ok(dir)
    }

    /// Closes every repo unused for `chat_idle_days` as of `now`. Answers the folders closed.
    pub fn expire_idle(&self, now: SystemTime) -> io::Result<Vec<PathBuf>> {
        let idle = Duration::from_secs(self.limits.chat_idle_days.saturating_mul(86_400));
        let mut closed = Vec::new();
        for (dir, used) in self.open_repos() {
            let age = now.duration_since(used).unwrap_or_default();
            if age >= idle {
                self.close(&dir)?;
                closed.push(dir);
            }
        }
        Ok(closed)
    }
}
