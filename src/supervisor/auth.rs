//! Tokens on the supervisor's own routes.
//!
//! The supervisor checks tokens only on the routes it answers itself. Traffic
//! for a Bot (`/bots/<name>/...`) is forwarded with its token untouched, and
//! that Bot's gateway enforces its own security.
//!
//! Two kinds of token, both signed with the bots root's shared key:
//! - **chat token**: what a Bot's `/v1/login` mints (`aud "/ws"`). Enough to
//!   read the roster.
//! - **supervisor-admin token**: `aud "/supervisor"`, `role "admin"`, minted by
//!   `rust-bot bots admin-token`. Required for lifecycle methods. Its audience
//!   is not `/ws`, so no Bot gateway accepts it.

use axum::Json;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::channels::websocket::types::DEFAULT_AUD;
use crate::security::jwt::{
    Claims, JwtValidationOpts, UserRole, generate_jwt_token, validate_jwt_token,
};
use crate::supervisor::create::TOKEN_ISSUER;
use crate::supervisor::registry::BotStore;

/// Audience of supervisor-admin tokens.
pub const SUPERVISOR_AUDIENCE: &str = "/supervisor";
/// `purpose` claim of supervisor-admin tokens.
pub const SUPERVISOR_PURPOSE: &str = "supervisor";

/// Why a request to a supervisor route was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// No bearer token. HTTP 401.
    Missing,
    /// The token is not valid here. HTTP 401.
    Invalid,
    /// A valid token without the rights this route needs. HTTP 403.
    Forbidden,
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            AuthError::Missing => (StatusCode::UNAUTHORIZED, "a bearer token is required"),
            AuthError::Invalid => (StatusCode::UNAUTHORIZED, "the token is not valid"),
            AuthError::Forbidden => (
                StatusCode::FORBIDDEN,
                "this needs a supervisor-admin token (rust-bot bots admin-token)",
            ),
        };
        error_response(status, message)
    }
}

/// A JSON error in the gateway's shape, `{"error": {"message", "code"}}`, so
/// the web client shows the supervisor's errors the way it shows a Bot's.
pub fn error_response(status: StatusCode, message: impl Into<String>) -> Response {
    let body = json!({ "error": { "message": message.into(), "code": status.as_u16() } });
    (status, Json(body)).into_response()
}

/// The token of an `Authorization: Bearer <token>` header.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// Accept any valid chat token (what a Bot's login mints).
pub fn check_chat_token(token: Option<&str>, public_key_pem: &[u8]) -> Result<Claims, AuthError> {
    let token = token.ok_or(AuthError::Missing)?;
    validate(token, public_key_pem, DEFAULT_AUD).ok_or(AuthError::Invalid)
}

/// Accept only a supervisor-admin token. A valid chat token is a known user
/// without supervisor rights, so it gets [`AuthError::Forbidden`], not
/// [`AuthError::Invalid`].
pub fn check_admin_token(token: Option<&str>, public_key_pem: &[u8]) -> Result<Claims, AuthError> {
    let token = token.ok_or(AuthError::Missing)?;
    match validate(token, public_key_pem, SUPERVISOR_AUDIENCE) {
        Some(claims) if claims.role.is_admin() => Ok(claims),
        Some(_) => Err(AuthError::Forbidden),
        None if validate(token, public_key_pem, DEFAULT_AUD).is_some() => Err(AuthError::Forbidden),
        None => Err(AuthError::Invalid),
    }
}

/// Mint a supervisor-admin token for `email`, valid for `months`.
pub fn mint_admin_token(store: &BotStore, email: &str, months: u32) -> Result<String, String> {
    generate_jwt_token(
        store.private_key_path(),
        TOKEN_ISSUER,
        SUPERVISOR_AUDIENCE,
        SUPERVISOR_PURPOSE,
        months,
        Some(email.to_string()),
        Some(UserRole::Admin),
    )
    .map(|generated| generated.token)
    .map_err(|e| e.to_string())
}

fn validate(token: &str, public_key_pem: &[u8], audience: &str) -> Option<Claims> {
    let options = JwtValidationOpts {
        iss: TOKEN_ISSUER.to_string(),
        aud: audience.to_string(),
    };
    validate_jwt_token(token, public_key_pem, &options).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::create::ensure_shared_credentials;

    /// A bots root with keys, its public key, and a way to mint chat tokens
    /// the way a Bot's login does.
    struct Keys {
        _root: tempfile::TempDir,
        store: BotStore,
        public_pem: Vec<u8>,
    }

    impl Keys {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let store = BotStore::new(root.path());
            ensure_shared_credentials(&store).unwrap();
            let public_pem = std::fs::read(store.public_key_path()).unwrap();
            Self {
                _root: root,
                store,
                public_pem,
            }
        }

        fn chat_token(&self, role: UserRole) -> String {
            generate_jwt_token(
                self.store.private_key_path(),
                TOKEN_ISSUER,
                DEFAULT_AUD,
                "webui",
                1,
                Some("user@example.test".into()),
                Some(role),
            )
            .unwrap()
            .token
        }
    }

    #[test]
    fn an_admin_token_passes_the_admin_check() {
        let keys = Keys::new();
        let token = mint_admin_token(&keys.store, "admin@example.test", 1).unwrap();
        let claims = check_admin_token(Some(&token), &keys.public_pem).unwrap();
        assert_eq!(claims.sub, "admin@example.test");
    }

    #[test]
    fn a_chat_token_is_forbidden_on_lifecycle_routes_even_for_a_gateway_admin() {
        let keys = Keys::new();
        for role in [UserRole::User, UserRole::Admin] {
            let token = keys.chat_token(role);
            assert_eq!(
                check_admin_token(Some(&token), &keys.public_pem),
                Err(AuthError::Forbidden)
            );
        }
    }

    #[test]
    fn a_missing_or_garbage_token_is_unauthorized() {
        let keys = Keys::new();
        assert_eq!(
            check_admin_token(None, &keys.public_pem),
            Err(AuthError::Missing)
        );
        assert_eq!(
            check_admin_token(Some("not-a-jwt"), &keys.public_pem),
            Err(AuthError::Invalid)
        );
        assert_eq!(
            check_chat_token(None, &keys.public_pem),
            Err(AuthError::Missing)
        );
    }

    #[test]
    fn a_supervisor_token_is_not_a_chat_token() {
        let keys = Keys::new();
        let admin = mint_admin_token(&keys.store, "admin@example.test", 1).unwrap();
        // The same audience check a Bot gateway applies (`aud` = `/ws`).
        assert_eq!(
            check_chat_token(Some(&admin), &keys.public_pem),
            Err(AuthError::Invalid)
        );
        let chat = keys.chat_token(UserRole::User);
        assert!(check_chat_token(Some(&chat), &keys.public_pem).is_ok());
    }

    #[test]
    fn bearer_tokens_are_read_from_the_authorization_header() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer abc.def".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc.def"));
        headers.insert(header::AUTHORIZATION, "Basic xyz".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
    }
}
