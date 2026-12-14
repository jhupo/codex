use crate::{
    auth_bridge::Credentials,
    config::Config,
    error::{Failure, Result},
};
use axum::http::{HeaderMap, StatusCode};
use codex_api::{
    ApiError, Compression, Provider, ReqwestTransport, ResponsesClient, RetryConfig, TransportError,
};
use codex_client::{EncodedJsonBody, StreamResponse};
use std::{sync::Arc, time::Duration};

pub struct Upstream {
    transport: ReqwestTransport,
    provider: Provider,
    pub credentials: Arc<Credentials>,
}

impl Upstream {
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let credentials = Arc::new(Credentials::new(config).await?);
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(config.connect)
            .redirect(reqwest::redirect::Policy::none());
        if config.base.starts_with("http://") {
            builder = builder.no_proxy();
        }
        let client = builder.build()?;
        let transport = ReqwestTransport::new(client.clone());
        let provider = Provider {
            name: "relay".into(),
            base_url: config.base.clone(),
            query_params: None,
            headers: HeaderMap::new(),
            retry: RetryConfig {
                max_attempts: 0,
                base_delay: Duration::ZERO,
                retry_429: false,
                retry_5xx: false,
                retry_transport: false,
            },
            stream_idle_timeout: config.idle,
        };
        let keys = Arc::downgrade(&credentials);
        let base = config.base.clone();
        let cooldown = config.cooldown;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(cooldown).await;
                let Some(keys) = keys.upgrade() else {
                    break;
                };
                keys.recover(&client, &base).await;
            }
        });
        Ok(Self {
            transport,
            provider,
            credentials,
        })
    }

    pub async fn send(
        &self,
        mut body: EncodedJsonBody,
        attempts: &mut u8,
    ) -> Result<StreamResponse> {
        body.omit_from_logs();
        let mut key = self
            .credentials
            .current()
            .await
            .ok_or_else(Failure::unavailable)?;
        loop {
            *attempts += 1;
            let client =
                ResponsesClient::new(self.transport.clone(), self.provider.clone(), key.clone());
            let result = client
                .stream_raw(body.clone(), HeaderMap::new(), Compression::None)
                .await;
            let (status, headers) = match result {
                Ok(response) if response.status == StatusCode::OK => return Ok(response),
                Ok(response) => (response.status, response.headers),
                Err(ApiError::Transport(TransportError::Http {
                    status, headers, ..
                })) => (status, headers.unwrap_or_default()),
                Err(ApiError::Api { status, .. }) => (status, HeaderMap::new()),
                Err(ApiError::Transport(TransportError::Timeout)) => return Err(Failure::timeout()),
                Err(_) => return Err(Failure::protocol()),
            };
            if status == StatusCode::UNAUTHORIZED
                && let Some(next) = self.credentials.rejected(key.version, *attempts == 1).await
            {
                key = next;
                continue;
            }
            return Err(Failure::upstream(status, &headers));
        }
    }
}
