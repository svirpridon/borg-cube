//! The web UI (PLAN.md "Web UI"). Filled in at M6.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::task::JoinHandle;

use crate::config::Config;
use crate::daemon::Daemon;

pub struct WebState {}

impl WebState {
    pub fn new(_cfg: &Config) -> WebState {
        WebState {}
    }
    pub fn config_changed(&self, _cfg: &Config) {}
    pub fn announce_setup(&self, _cfg: &Config) {}
    pub fn setup_url(&self, _cfg: &Config) -> Result<String, String> {
        Err("the web UI is not implemented yet".into())
    }
}

pub async fn start(d: Arc<Daemon>) -> Result<JoinHandle<()>, String> {
    d.web_bound.store(true, Ordering::SeqCst);
    Ok(tokio::spawn(async {}))
}
