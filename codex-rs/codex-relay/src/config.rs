use anyhow::{Context, Result, ensure};
use std::{env, net::SocketAddr, path::PathBuf, time::Duration};

pub struct Config {
    pub listen: SocketAddr,
    pub access: PathBuf,
    pub codex_home: PathBuf,
    pub models: Vec<String>,
    pub blocked: Vec<String>,
    pub strict_fields: bool,
    pub instructions: Option<String>,
    pub fallback: bool,
    pub in_flight: usize,
    pub sessions: usize,
    pub max_body: usize,
    pub max_event: usize,
    pub ttl: Duration,
    pub connect: Duration,
    pub first: Duration,
    pub idle: Duration,
    pub total: Duration,
    pub cooldown: Duration,
    pub drain: Duration,
}

fn number(key: &str, default: usize) -> Result<usize> {
    let value = env::var(key)
        .map_or(Ok(default), |s| s.parse())
        .with_context(|| key.to_owned())?;
    ensure!((1..=1_073_741_824).contains(&value), "invalid {key}");
    Ok(value)
}

fn seconds(key: &str, default: usize) -> Result<Duration> {
    Ok(Duration::from_secs(number(key, default)? as u64))
}

fn list(key: &str) -> Vec<String> {
    env::var(key)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}

impl Config {
    pub fn load() -> Result<Self> {
        for key in [
            "UPSTREAM_BASE_URL",
            "UPSTREAM_API_KEY_FILE",
            codex_login::REFRESH_TOKEN_URL_OVERRIDE_ENV_VAR,
        ] {
            ensure!(
                env::var_os(key).is_none(),
                "{key} is unsupported in ChatGPT OAuth mode"
            );
        }
        let codex_home = PathBuf::from(env::var_os("CODEX_HOME").context("CODEX_HOME required")?);
        ensure!(
            codex_home.is_absolute() && codex_home.is_dir(),
            "CODEX_HOME must be an absolute directory"
        );
        let models = list("ALLOWED_MODELS");
        ensure!(!models.is_empty(), "ALLOWED_MODELS required");
        Ok(Self {
            listen: env::var("LISTEN_ADDR")
                .unwrap_or_else(|_| "127.0.0.1:9000".into())
                .parse()?,
            codex_home,
            access: env::var("RELAY_ACCESS_TOKEN_FILE")
                .context("RELAY_ACCESS_TOKEN_FILE required")?
                .into(),
            models,
            blocked: list("BLOCKED_TERMS"),
            strict_fields: env::var("STRICT_FIELDS")
                .unwrap_or_else(|_| "false".into())
                .parse()?,
            instructions: env::var("DEFAULT_INSTRUCTIONS")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            fallback: env::var("DEV_SESSION_FALLBACK")
                .unwrap_or_else(|_| "false".into())
                .parse()?,
            in_flight: number("MAX_IN_FLIGHT", 8)?,
            sessions: number("MAX_SESSIONS", 1024)?,
            max_body: number("MAX_BODY_BYTES", 8388608)?,
            max_event: number("MAX_SSE_EVENT_BYTES", 8388608)?,
            ttl: seconds("SESSION_TTL_SECS", 1800)?,
            connect: seconds("CONNECT_TIMEOUT_SECS", 10)?,
            first: seconds("FIRST_BYTE_TIMEOUT_SECS", 60)?,
            idle: seconds("STREAM_IDLE_SECS", 90)?,
            total: seconds("TOTAL_TIMEOUT_SECS", 900)?,
            cooldown: seconds("RELOAD_COOLDOWN_SECS", 10)?,
            drain: seconds("DRAIN_SECS", 30)?,
        })
    }
}
