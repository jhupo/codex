use crate::{
    auth_bridge::Credentials,
    config::Config,
    error::{Failure, Result},
};
use axum::http::{HeaderMap, StatusCode};
use codex_api::{
    ApiError, Compression, Provider, ReqwestTransport, ResponsesClient, TransportError,
};
use codex_client::{EncodedJsonBody, StreamResponse};
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::auth::AuthMode;
use std::sync::Arc;

pub struct Upstream {
    transport: ReqwestTransport,
    provider: Provider,
    pub credentials: Arc<Credentials>,
}

impl Upstream {
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let credentials = Arc::new(Credentials::new(config).await?);
        let builder = reqwest::Client::builder()
            .use_rustls_tls()
            .connect_timeout(config.connect)
            .redirect(reqwest::redirect::Policy::none());
        let client = codex_http_client::build_reqwest_client_with_custom_ca(builder)?;
        let transport = ReqwestTransport::new(client);
        let mut info = ModelProviderInfo::create_openai_provider(None);
        info.env_http_headers = None;
        info.request_max_retries = Some(0);
        info.stream_max_retries = Some(0);
        info.supports_websockets = false;
        let mut provider = info.to_api_provider(Some(AuthMode::Chatgpt))?;
        provider
            .headers
            .extend(codex_login::default_client::default_headers());
        provider.stream_idle_timeout = config.idle;
        provider.retry.retry_5xx = false;
        provider.retry.retry_transport = false;
        Ok(Self {
            transport,
            provider,
            credentials,
        })
    }

    pub async fn send(
        &self,
        mut body: EncodedJsonBody,
        headers: HeaderMap,
        attempts: &mut u8,
    ) -> Result<StreamResponse> {
        body.omit_from_logs();
        let mut snapshot = self
            .credentials
            .current()
            .await
            .ok_or_else(Failure::unavailable)?;
        loop {
            *attempts += 1;
            let client = ResponsesClient::new(
                self.transport.clone(),
                self.provider.clone(),
                snapshot.provider.clone(),
            );
            let result = client
                .stream_raw(body.clone(), headers.clone(), Compression::None)
                .await;
            let (status, headers) = match result {
                Ok(response) if response.status == StatusCode::OK => return Ok(response),
                Ok(response) => (response.status, response.headers),
                Err(ApiError::Transport(TransportError::Http {
                    status, headers, ..
                })) => (status, headers.unwrap_or_default()),
                Err(ApiError::Api { status, .. }) => (status, HeaderMap::new()),
                Err(ApiError::Transport(TransportError::Timeout)) => return Err(Failure::timeout()),
                Err(_) => {
                    println!(
                        "{}",
                        serde_json::json!({"event":"upstream_transport_error"})
                    );
                    return Err(Failure::protocol());
                }
            };
            println!(
                "{}",
                serde_json::json!({"event":"upstream_http_error", "status":status.as_u16()})
            );
            if status == StatusCode::UNAUTHORIZED {
                let credentials = self.credentials.clone();
                let retry = *attempts == 1;
                // Finish persisting a rotated grant even if the client disconnects.
                let recovery =
                    tokio::spawn(async move { credentials.rejected(snapshot, retry).await });
                if let Ok(Some(next)) = recovery.await {
                    snapshot = next;
                    continue;
                }
            }
            return Err(Failure::upstream(status, &headers));
        }
    }
}
