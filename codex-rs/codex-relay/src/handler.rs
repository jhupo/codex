use crate::{
    auth_bridge::read_key,
    config::Config,
    error::{Failure, Result},
    extractor::{RelayRequest, single},
    session::Store,
    stream::{self, Transfer},
    upstream::Upstream,
};
use axum::{
    Json,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use codex_client::EncodedJsonBody;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    sync::Semaphore,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

pub struct App {
    pub config: Config,
    pub upstream: Upstream,
    pub sessions: Arc<Store>,
    pub permits: Arc<Semaphore>,
    pub draining: AtomicBool,
}

pub async fn ready(State(app): State<Arc<App>>) -> Response {
    let ready = !app.draining.load(Ordering::Acquire)
        && app.upstream.credentials.ready().await
        && read_key(&app.config.access)
            .await
            .is_some_and(|v| app.upstream.credentials.accepts(&v));
    if ready {
        Json(json!({"status":"ready"})).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"unavailable"})),
        )
            .into_response()
    }
}

pub async fn responses(State(app): State<Arc<App>>, req: Request) -> Response {
    let start = Instant::now();
    let id = Uuid::new_v4().to_string();
    let mut attempts = 0;
    let deadline = start + app.config.total;
    let result = timeout_at(
        deadline,
        handle(&app, req, &id, start, deadline, &mut attempts),
    )
    .await
    .unwrap_or_else(|_| Err(Failure::timeout()));
    let mut response = result.unwrap_or_else(|err| {
        let code = err.code;
        let response = err.response(&id);
        println!(
            "{}",
            json!({
                "request_id": id,
                "status": response.status().as_u16(),
                "end_reason": code,
                "upstream_attempts": attempts,
                "duration_ms": start.elapsed().as_millis(),
            })
        );
        response
    });
    if let Ok(value) = HeaderValue::from_str(&id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn media(value: &str, expected: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case(expected))
}

async fn handle(
    app: &App,
    req: Request,
    id: &str,
    start: Instant,
    deadline: Instant,
    attempts: &mut u8,
) -> Result<Response> {
    let cfg = &app.config;
    let (parts, body) = req.into_parts();
    let headers = &parts.headers;
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1
        || !headers
            .get(header::AUTHORIZATION)
            .is_some_and(|v| app.upstream.credentials.accepts(v))
    {
        return Err(Failure::new(
            StatusCode::UNAUTHORIZED,
            "invalid_relay_credentials",
        ));
    }
    if app.draining.load(Ordering::Acquire) {
        return Err(Failure::unavailable());
    }
    if parts.uri.query().is_some() {
        return Err(Failure::invalid());
    }
    if !single(headers, "content-type")?.is_some_and(|v| media(v, "application/json"))
        || single(headers, "content-encoding")?.is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Err(Failure::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_encoding",
        ));
    }
    let permit = app
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| Failure::new(StatusCode::TOO_MANY_REQUESTS, "relay_busy"))?;
    let raw = to_bytes(body, cfg.max_body)
        .await
        .map_err(|_| Failure::new(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"))?;
    let mut request = RelayRequest::parse(&raw, cfg)?;
    let mut lease = app.sessions.begin(&request, headers, cfg.fallback)?;
    request.prompt_cache_key = Some(lease.session.to_string());
    let encoded = EncodedJsonBody::encode(&request).map_err(|_| Failure::invalid())?;
    let (response, first) = timeout_at(deadline.min(Instant::now() + cfg.first), async {
        let mut response = app
            .upstream
            .send(encoded, lease.upstream_headers(), attempts)
            .await?;
        let content_type = response.headers.get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()).unwrap_or_default();
        let first = stream::first(&mut response.bytes).await.inspect_err(|_| {
            println!("{}", json!({"request_id":id,"event":"missing_first_chunk"}));
        })?;
        if !media(content_type, "text/event-stream") {
            let mime = content_type.split(';').next().unwrap_or_default().trim();
            let format = if first.starts_with(b"data:") || first.starts_with(b"event:") {
                "sse"
            } else if first.starts_with(b"{") {
                "json"
            } else { "other" };
            let mime = mime.chars().filter(|c| c.is_ascii_alphanumeric() || "/.-+".contains(*c)).take(48).collect::<String>();
            println!("{}", json!({"request_id":id,"event":"unexpected_content_type","mime":mime,"format":format}));
            return Err(Failure::protocol());
        }
        Ok((response, first))
    })
    .await
    .map_err(|_| Failure::timeout())??;
    lease.capture_state(&response.headers);
    lease.committed = true;
    let transfer = Transfer {
        id: id.to_owned(),
        lease,
        permit,
        start,
        deadline,
        idle: cfg.idle,
        limit: cfg.max_event,
        attempts: *attempts,
        state_present: response.headers.contains_key("x-codex-turn-state"),
    };
    let body = transfer.body(first, response.bytes);
    let mut downstream = Response::new(body);
    downstream.headers_mut().insert(
        header::CONTENT_TYPE,
        response.headers[header::CONTENT_TYPE].clone(),
    );
    Ok(downstream)
}
