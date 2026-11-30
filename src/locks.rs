//! The daemon's per-repo mutex (PLAN.md "Split-brain operations"):
//! create, mount, prune, compact, check and listing of one repo never
//! overlap. borg's own lock (with `--lock-wait`) is the second line of
//! defence.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Default)]
pub struct Locks {
    mutexes: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    holders: Arc<Mutex<HashMap<String, String>>>,
}

/// Held while a job uses the repo; dropping it releases the repo.
pub struct RepoGuard {
    _guard: OwnedMutexGuard<()>,
    repo: String,
    holders: Arc<Mutex<HashMap<String, String>>>,
}

impl Drop for RepoGuard {
    fn drop(&mut self) {
        self.holders.lock().expect("lock").remove(&self.repo);
    }
}

impl Locks {
    fn mutex(&self, repo: &str) -> Arc<AsyncMutex<()>> {
        self.mutexes
            .lock()
            .expect("lock")
            .entry(repo.to_string())
            .or_default()
            .clone()
    }

    fn guard(&self, repo: &str, what: &str, g: OwnedMutexGuard<()>) -> RepoGuard {
        self.holders
            .lock()
            .expect("lock")
            .insert(repo.to_string(), what.to_string());
        RepoGuard {
            _guard: g,
            repo: repo.to_string(),
            holders: self.holders.clone(),
        }
    }

    /// Take the repo now, or say who has it.
    pub fn try_acquire(&self, repo: &str, what: &str) -> Result<RepoGuard, String> {
        match self.mutex(repo).try_lock_owned() {
            Ok(g) => Ok(self.guard(repo, what, g)),
            Err(_) => Err(self.holder(repo).unwrap_or_else(|| "another job".into())),
        }
    }

    /// Wait for the repo. `what` describes the job, for `status`.
    pub async fn acquire(&self, repo: &str, what: &str) -> RepoGuard {
        let g = self.mutex(repo).lock_owned().await;
        self.guard(repo, what, g)
    }

    pub fn holder(&self, repo: &str) -> Option<String> {
        self.holders.lock().expect("lock").get(repo).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn one_holder_at_a_time() {
        let l = Arc::new(Locks::default());
        let g = l.acquire("r", "create laptop").await;
        assert_eq!(l.holder("r").as_deref(), Some("create laptop"));
        assert_eq!(
            l.try_acquire("r", "x").err().as_deref(),
            Some("create laptop")
        );
        // other repos are independent
        let _o = l.try_acquire("other", "prune").unwrap();

        let l2 = l.clone();
        let waiter = tokio::spawn(async move {
            let _g = l2.acquire("r", "prune").await;
            l2.holder("r")
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        drop(g);
        assert_eq!(waiter.await.unwrap().as_deref(), Some("prune"));
        assert_eq!(l.holder("r"), None);
    }
}
