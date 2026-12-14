use anyhow::{Context, ensure};
use axum::http::{HeaderValue, header::AUTHORIZATION};
use codex_api::SharedAuthProvider;
use codex_http_client::{CHATGPT_ACCOUNT_ID_HEADER, HttpClientFactory, OutboundProxyPolicy};
use codex_login::{
    AuthConfig, AuthCredentialsStoreMode, AuthManager, AuthRouteConfig, CodexAuth,
    RefreshTokenError,
};
use codex_model_provider::auth_provider_from_auth;
use codex_protocol::{auth::AuthMode, config_types::ForcedLoginMethod};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex, Semaphore},
    time::Instant,
};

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

pub struct Snapshot {
    pub provider: SharedAuthProvider,
    auth: CodexAuth,
    revision: blake3::Hash,
}

struct Rejected {
    revision: blake3::Hash,
    retry_at: Option<Instant>,
}

impl Rejected {
    fn blocks(&self, snapshot: &Snapshot) -> bool {
        self.revision == snapshot.revision
            && self
                .retry_at
                .is_none_or(|deadline| Instant::now() < deadline)
    }
}

pub struct Credentials {
    manager: Arc<AuthManager>,
    account: String,
    user: Option<String>,
    recovery: Semaphore,
    failed: Mutex<Option<Rejected>>,
    cooldown: Duration,
    access_hash: blake3::Hash,
}

impl Credentials {
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let access = read_key(&config.access)
            .await
            .context("invalid relay key file")?;
        ensure!(
            !codex_login::is_workload_identity_selected(),
            "ChatGPT OAuth login required"
        );
        let manager = AuthManager::shared_from_auth_config_with_auth_modes(
            AuthConfig {
                codex_home: config.codex_home.clone(),
                auth_credentials_store_mode: AuthCredentialsStoreMode::File,
                keyring_backend_kind: Default::default(),
                forced_login_method: Some(ForcedLoginMethod::Chatgpt),
                forced_chatgpt_workspace_id: None,
                chatgpt_base_url: None,
                managed_auth_policy: Default::default(),
                auth_route_config: AuthRouteConfig::from_http_client_factory(
                    HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
                ),
            },
            false,
            vec![AuthMode::Chatgpt],
        )
        .await?;
        let auth = manager
            .auth_cached()
            .context("ChatGPT OAuth login required")?;
        let credentials = Self {
            manager,
            account: auth.get_account_id().context("ChatGPT account required")?,
            user: auth.get_chatgpt_user_id(),
            recovery: Semaphore::new(1),
            failed: Mutex::new(None),
            cooldown: config.cooldown,
            access_hash: blake3::hash(access.as_bytes()),
        };
        credentials
            .snapshot(auth)
            .context("invalid ChatGPT OAuth login")?;
        Ok(credentials)
    }

    pub fn accepts(&self, value: &HeaderValue) -> bool {
        blake3::hash(value.as_bytes()) == self.access_hash
    }

    // Bind each attempt to the native credential that actually authorized it.
    fn snapshot(&self, auth: CodexAuth) -> Option<Snapshot> {
        if !matches!(auth, CodexAuth::Chatgpt(_))
            || auth.get_account_id().as_deref() != Some(self.account.as_str())
            || auth.get_chatgpt_user_id() != self.user
        {
            return None;
        }
        let provider = auth_provider_from_auth(&auth);
        let headers = provider.to_auth_headers().ok()?;
        let bearer = headers.get(AUTHORIZATION)?;
        if bearer.as_bytes().len() <= b"Bearer ".len()
            || self.accepts(bearer)
            || headers.get(CHATGPT_ACCOUNT_ID_HEADER)?.is_empty()
        {
            return None;
        }
        Some(Snapshot {
            provider,
            auth,
            revision: blake3::hash(bearer.as_bytes()),
        })
    }

    // Reconcile logout or a new login on disk without making readiness send requests.
    async fn load(&self, refresh: bool) -> Option<Snapshot> {
        self.manager.reload_with_cached_auth().await.ok()?;
        let snapshot = self.snapshot(self.manager.auth_cached()?)?;
        if self
            .failed
            .lock()
            .await
            .as_ref()
            .is_some_and(|f| f.blocks(&snapshot))
        {
            return None;
        }
        if refresh {
            self.snapshot(self.manager.auth().await?)
        } else {
            Some(snapshot)
        }
    }

    pub async fn ready(&self) -> bool {
        self.load(false).await.is_some()
    }

    pub async fn current(&self) -> Option<Snapshot> {
        self.load(true).await
    }

    pub async fn rejected(&self, sent: Snapshot, retry: bool) -> Option<Snapshot> {
        let _permit = self.recovery.acquire().await.ok()?;
        let current = self.snapshot(self.manager.auth_cached()?)?;
        if self
            .failed
            .lock()
            .await
            .as_ref()
            .is_some_and(|f| f.blocks(&current))
        {
            return None;
        }
        if sent.revision != current.revision {
            return retry.then_some(current);
        }
        let mut retry_at = None;
        if retry {
            match self.manager.refresh_token_if_unchanged(&sent.auth).await {
                Ok(()) => {
                    let next = self.snapshot(self.manager.auth_cached()?)?;
                    if next.revision != sent.revision {
                        println!("{}", serde_json::json!({"event":"oauth_refreshed"}));
                        return Some(next);
                    }
                }
                Err(RefreshTokenError::Transient(_)) => {
                    retry_at = Some(Instant::now() + self.cooldown)
                }
                Err(_) => {}
            }
        }
        *self.failed.lock().await = Some(Rejected {
            revision: sent.revision,
            retry_at,
        });
        None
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
