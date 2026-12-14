use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::AuthRouteConfig;
use codex_login::CLIENT_ID;
use codex_login::ServerOptions;
use codex_login::run_device_code_login;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("Set CODEX_HOME to the relay data directory"))?;
    let factory = HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy);
    let options = ServerOptions::new(
        home,
        CLIENT_ID.to_string(),
        None,
        AuthCredentialsStoreMode::File,
        AuthKeyringBackendKind::default(),
        AuthRouteConfig::from_http_client_factory(factory),
    );
    run_device_code_login(options).await?;
    eprintln!("Login successful");
    Ok(())
}
