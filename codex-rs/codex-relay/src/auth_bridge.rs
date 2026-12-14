use axum::http::{HeaderMap, HeaderValue, header::AUTHORIZATION};
use codex_api::{AuthError, AuthProvider};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

use crate::config::Config;

pub async fn read_key(path: &Path) -> Option<HeaderValue> {
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    let key = raw.trim();
    if key.is_empty() || key.len() > 8192 || key.bytes().any(|b| !b.is_ascii_graphic()) {
        return None;
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {key}")).ok()?;
    header.set_sensitive(true);
    Some(header)
}

// A request binds to an immutable generation, including while another request reloads.
pub struct Snapshot {
    pub header: HeaderValue,
    pub version: u64,
}
impl AuthProvider for Snapshot {
    fn add_auth_headers(&self, headers: &mut HeaderMap) -> Result<(), AuthError> {
        headers.insert(AUTHORIZATION, self.header.clone());
        Ok(())
    }
}

struct State {
    key: Arc<Snapshot>,
    failed: Option<Instant>,
}

pub struct Credentials {
    state: Mutex<State>,
    reload: Semaphore,
    path: PathBuf,
    cooldown: Duration,
    access_hash: blake3::Hash,
}

impl Credentials {
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let access = read_key(&config.access)
            .await
            .ok_or_else(|| anyhow::anyhow!("invalid relay key file"))?;
        let header = read_key(&config.project)
            .await
            .ok_or_else(|| anyhow::anyhow!("invalid project key file"))?;
        anyhow::ensure!(access != header, "relay and project keys must differ");
        Ok(Self {
            reload: Semaphore::new(1),
            state: Mutex::new(State {
                key: Arc::new(Snapshot { header, version: 1 }),
                failed: None,
            }),
            path: config.project.clone(),
            cooldown: config.cooldown,
            access_hash: blake3::hash(access.as_bytes()),
        })
    }
    pub fn accepts(&self, value: &HeaderValue) -> bool {
        blake3::hash(value.as_bytes()) == self.access_hash
    }
    pub async fn current(&self) -> Option<Arc<Snapshot>> {
        let state = self.state.lock().await;
        state.failed.is_none().then(|| state.key.clone())
    }
    async fn replacement(&self, key: &Snapshot) -> Option<Arc<Snapshot>> {
        let header = read_key(&self.path).await?;
        if self.accepts(&header) || header == key.header {
            return None;
        }
        Some(Arc::new(Snapshot {
            header,
            version: key.version + 1,
        }))
    }
    pub async fn rejected(&self, version: u64, retry: bool) -> Option<Arc<Snapshot>> {
        // Only the first rejection of a generation reads the file. Readers never wait on disk I/O.
        let _permit = self.reload.acquire().await.ok()?;
        let current = self.current().await?;
        if current.version != version {
            return retry.then_some(current);
        }
        let replacement = if retry {
            self.replacement(&current).await
        } else {
            None
        };
        let mut state = self.state.lock().await;
        if let Some(new) = replacement {
            state.key = new.clone();
            println!(
                "{}",
                serde_json::json!({"event":"key_reloaded", "version":new.version})
            );
            return Some(new);
        }
        state.failed = Some(Instant::now());
        None
    }

    // A single background task probes a changed key. Readiness itself never sends API calls.
    pub async fn recover(&self, client: &reqwest::Client, base: &str) {
        let key = {
            let state = self.state.lock().await;
            if !state.failed.is_some_and(|t| t.elapsed() >= self.cooldown) {
                return;
            }
            state.key.clone()
        };
        let Some(new) = self.replacement(&key).await else {
            return;
        };
        let result = client
            .get(format!("{}/models", base.trim_end_matches('/')))
            .timeout(Duration::from_secs(10))
            .header(AUTHORIZATION, new.header.clone())
            .send()
            .await;
        let Ok(_permit) = self.reload.acquire().await else {
            return;
        };
        let mut state = self.state.lock().await;
        if state.key.version == key.version && result.is_ok_and(|r| r.status().is_success()) {
            state.key = new;
            state.failed = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_complete_key_and_reject_empty_or_multiline_files() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("key");
        assert!(read_key(&path).await.is_none());
        for invalid in ["", "  ", "test\nother", "test key"] {
            tokio::fs::write(&path, invalid).await?;
            assert!(read_key(&path).await.is_none());
        }
        tokio::fs::write(&path, "test-key\n").await?;
        assert!(
            read_key(&path)
                .await
                .is_some_and(|key| key.is_sensitive() && key == "Bearer test-key")
        );
        Ok(())
    }
}
