use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header::RETRY_AFTER};
use axum::response::{IntoResponse, Response};
use serde_json::json;

#[derive(Debug)]
pub struct Failure {
    status: StatusCode,
    pub code: &'static str,
    pub field: Option<String>,
    retry: Option<HeaderValue>,
}

pub type Result<T> = std::result::Result<T, Failure>;

impl Failure {
    pub fn new(status: StatusCode, code: &'static str) -> Self {
        Self {
            status,
            code,
            field: None,
            retry: None,
        }
    }
    pub fn bad(code: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code)
    }
    pub fn invalid() -> Self {
        Self::bad("invalid_request")
    }
    pub fn unavailable() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable")
    }
    pub fn timeout() -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "upstream_timeout")
    }
    pub fn protocol() -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "invalid_upstream_response")
    }
    pub fn upstream(status: StatusCode, headers: &HeaderMap) -> Self {
        let mut error = match status {
            StatusCode::UNAUTHORIZED => Self::new(StatusCode::BAD_GATEWAY, "upstream_auth_invalid"),
            StatusCode::TOO_MANY_REQUESTS => Self::new(status, "upstream_rate_limited"),
            StatusCode::FORBIDDEN => Self::new(status, "model_access_denied"),
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => {
                Self::bad("upstream_invalid_request")
            }
            StatusCode::GATEWAY_TIMEOUT | StatusCode::REQUEST_TIMEOUT => Self::timeout(),
            StatusCode::SERVICE_UNAVAILABLE => Self::unavailable(),
            _ => Self::protocol(),
        };
        if matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::UNAUTHORIZED
        ) {
            error.retry = headers
                .get(RETRY_AFTER)
                .filter(|v| {
                    v.to_str().is_ok_and(|s| {
                        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                            || httpdate::parse_http_date(s).is_ok()
                    })
                })
                .cloned();
        }
        error
    }
    pub fn response(self, id: &str) -> Response {
        let mut response=(self.status,Json(json!({"error":{"type":"relay_error","code":self.code,"message":self.code.replace('_'," "),"param":self.field},"request_id":id}))).into_response();
        let health = match self.code {
            "upstream_auth_invalid" => Some("auth_invalid"),
            "upstream_rate_limited" => Some("rate_limited"),
            _ => None,
        };
        if let Some(value) = health {
            response
                .headers_mut()
                .insert("x-relay-account-health", HeaderValue::from_static(value));
        }
        if let Some(value) = self.retry {
            response.headers_mut().insert(RETRY_AFTER, value);
        }
        response
    }
}
