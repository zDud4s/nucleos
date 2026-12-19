//! The bridge to the machine-wide heavy queue (§4.5): `heavy.py status --json`, cached so any
//! number of pollers costs one Python process per [`TTL`].

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::time::Instant;

pub const TTL: Duration = Duration::from_secs(3);
const TIMEOUT: Duration = Duration::from_secs(10);

/// The last answer, a failure included, so a broken script is not rerun on every poll.
#[derive(Default)]
pub struct HeavyCache {
    last: tokio::sync::Mutex<Option<(Instant, Result<Value, String>)>>,
}

impl HeavyCache {
    /// The cached answer while it is younger than [`TTL`], else one `probe`. Callers that arrive
    /// during a probe wait for it instead of starting their own.
    pub async fn get<F: Future<Output = Result<Value, String>>>(
        &self,
        probe: impl FnOnce() -> F,
    ) -> Result<Value, String> {
        let mut last = self.last.lock().await;
        if let Some((at, answer)) = last.as_ref()
            && at.elapsed() < TTL
        {
            return answer.clone();
        }
        let answer = probe().await;
        *last = Some((Instant::now(), answer.clone()));
        answer
    }
}

/// In order: `NUCLEOS_HEAVY_SCRIPT`, `scripts/heavy.py` of the working directory (as the capacity
/// probe), then the repo the running copy was built from, named by the `repo:` line of the
/// `built-from.txt` that `run-daemon.ps1` writes beside the exe.
fn script() -> Option<std::path::PathBuf> {
    if let Some(script) = std::env::var_os("NUCLEOS_HEAVY_SCRIPT").filter(|s| !s.is_empty()) {
        return Some(script.into());
    }
    let in_repo = |root: &std::path::Path| {
        let script = root.join("scripts").join("heavy.py");
        script.is_file().then_some(script)
    };
    if let Some(found) = std::env::current_dir().ok().as_deref().and_then(in_repo) {
        return Some(found);
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    // The staged copy (`<run dir>/nucleos-core.exe`) names its repo in the marker; a binary run
    // straight from `<repo>/target/<profile>/` has the repo above it.
    std::fs::read_to_string(dir.join("built-from.txt"))
        .ok()
        .and_then(|note| {
            note.lines()
                .find_map(|line| line.strip_prefix("repo:"))
                .and_then(|repo| in_repo(std::path::Path::new(repo.trim())))
        })
        .or_else(|| dir.ancestors().skip(1).find_map(in_repo))
}

pub async fn status() -> Result<Value, String> {
    let script = script().ok_or_else(|| "heavy.py not found".to_owned())?;
    let mut command = tokio::process::Command::new("python");
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    command
        .arg(script)
        .args(["status", "--json"])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| "heavy.py status timed out".to_owned())?
        .map_err(|error| format!("could not run heavy.py: {error}"))?;
    if !output.status.success() {
        return Err(format!("heavy.py status failed: {}", output.status));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("heavy.py status is not JSON: {error}"))
}

/// How long a snapshot waits for the queue before going out without it.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(2);

/// The cached status for the `machine` stage. `None` when `heavy.py` fails or takes longer than
/// [`SNAPSHOT_WAIT`]; a slow probe goes on and fills the cache for the next reader.
pub async fn for_snapshot(cache: &Arc<HeavyCache>) -> Option<Value> {
    let cache = cache.clone();
    let probe = tokio::spawn(async move { cache.get(status).await });
    tokio::time::timeout(SNAPSHOT_WAIT, probe)
        .await
        .ok()?
        .ok()?
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn an_answer_is_reused_until_it_expires() {
        tokio::time::pause();
        let cache = HeavyCache::default();
        let calls = AtomicUsize::new(0);
        let probe = || async { Ok(Value::from(calls.fetch_add(1, Ordering::SeqCst))) };

        assert_eq!(cache.get(probe).await, Ok(Value::from(0)));
        tokio::time::advance(TTL - Duration::from_millis(1)).await;
        assert_eq!(cache.get(probe).await, Ok(Value::from(0)));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(cache.get(probe).await, Ok(Value::from(1)));
    }

    #[tokio::test]
    async fn a_failure_is_cached_too() {
        tokio::time::pause();
        let cache = HeavyCache::default();

        let failed = cache.get(|| async { Err("down".to_owned()) }).await;
        let again = cache.get(|| async { Ok(Value::Null) }).await;

        assert_eq!(failed, Err("down".to_owned()));
        assert_eq!(again, failed);
    }
}
