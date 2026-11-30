//! Shared REST client pieces reused by both chat frontends.
//!
//! `login()` posts to `/v1/login`, a REST endpoint exposed identically by
//! both the `rust-bot api` server and the WebSocket gateway. Requests are
//! relative so the call works unmodified whether the frontend is served
//! same-origin or proxied during `trunk serve`.

use gloo_net::http::Request;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct ApiError {
    pub message: String,
}

impl ApiError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

#[derive(Debug, Serialize)]
struct LoginRequest<'a> {
    email: &'a str,
    password: &'a str,
}

#[derive(Debug, Deserialize)]
struct LoginResponse {
    token: String,
}

/// `GET /v1/auth/config`'s response body — mirrors the server's
/// `AuthConfigResponse` (`src/api/login.rs`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthConfig {
    /// Whether the web UI must sign in before opening a WebSocket connection.
    /// `false` on an instance that allows guest use.
    pub require_login: bool,
    /// Whether `/v1/login` can mint tokens at all. Can be `true` even when
    /// `require_login` is `false` — a guest-capable instance may still offer
    /// optional sign-in.
    pub login_available: bool,
    /// rust-bot package version this process is running. Empty when an older
    /// server omits the field.
    #[serde(default)]
    pub version: String,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    message: String,
}

/// Build an [`ApiError`] from a non-2xx response, preferring the server's
/// structured `{"error": {"message": ...}}` body when present.
pub async fn error_from_response(resp: gloo_net::http::Response) -> ApiError {
    let status = resp.status();
    match resp.json::<ErrorBody>().await {
        Ok(body) => ApiError::new(body.error.message),
        Err(_) => ApiError::new(format!("Request failed with status {status}")),
    }
}

/// `path` under `base`: `""` for the page's own server, or a prefix such as
/// `/bots/<name>` (a Bot behind a supervisor) or `/supervisor`.
pub fn api_url(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

/// Authenticate with email/password at `{base}/v1/login` and return a freshly
/// minted JWT.
pub async fn login(base: &str, email: &str, password: &str) -> Result<String, ApiError> {
    let resp = Request::post(&api_url(base, "/v1/login"))
        .json(&LoginRequest { email, password })
        .map_err(|e| ApiError::new(e.to_string()))?
        .send()
        .await
        .map_err(|e| ApiError::new(e.to_string()))?;

    if !resp.ok() {
        return Err(error_from_response(resp).await);
    }

    resp.json::<LoginResponse>()
        .await
        .map(|body| body.token)
        .map_err(|e| ApiError::new(e.to_string()))
}

/// Discover whether this gateway/API instance requires login before the web
/// UI can be used at all. Unauthenticated by design (see
/// `AuthConfigResponse`'s doc comment server-side): a frontend has to call
/// this before it knows whether it even has credentials to send, so it must
/// not be gated behind a token itself. `base` as in [`login`].
pub async fn fetch_auth_config(base: &str) -> Result<AuthConfig, ApiError> {
    let resp = Request::get(&api_url(base, "/v1/auth/config"))
        .send()
        .await
        .map_err(|e| ApiError::new(e.to_string()))?;

    if !resp.ok() {
        return Err(error_from_response(resp).await);
    }

    resp.json::<AuthConfig>()
        .await
        .map_err(|e| ApiError::new(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::api_url;

    #[test]
    fn api_urls_sit_under_their_base() {
        assert_eq!(api_url("", "/v1/login"), "/v1/login");
        assert_eq!(api_url("/bots/alpha", "/v1/login"), "/bots/alpha/v1/login");
        assert_eq!(api_url("/supervisor/", "/v1/login"), "/supervisor/v1/login");
    }
}
