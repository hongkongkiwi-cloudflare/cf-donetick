use crate::db::{first, now_iso};
use crate::error::{ApiError, ApiResult};
use crate::jwt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use worker::*;

pub const API_TOKEN_PREFIX: &str = "dt_";

pub const API_TOKEN_SCOPES: &[&str] = &[
    "chores:read", "chores:write", "chores:execute", "chores:delete",
    "chores:history:write", "chores:approve", "circle:read", "profile:read",
    "labels:read", "labels:write", "labels:delete", "filters:read", "filters:write",
    "filters:delete", "projects:read", "projects:write", "projects:delete",
    "things:read", "things:write", "rewards:read", "rewards:write", "rewards:delete",
    "rewards:redeem", "rewards:approve",
];

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    pub id: String,
    pub exp: i64,
    pub iat: i64,
    pub orig_iat: i64,
}

#[derive(Debug, Clone)]
pub struct CurrentUser {
    pub id: i64,
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub circle_id: i64,
    pub timezone: String,
    pub image: String,
    pub role: String,
    pub disabled: bool,
    pub mfa_enabled: bool,
    pub api_token_id: Option<i64>,
    pub api_scopes: Vec<String>,
}

impl CurrentUser {
    pub fn is_admin_or_manager(&self) -> bool {
        self.role == "admin" || self.role == "manager"
    }
    pub fn is_api_token(&self) -> bool {
        self.api_token_id.is_some()
    }
    pub fn has_scope(&self, scope: &str) -> bool {
        match &self.api_token_id {
            None => true,
            Some(_) => self.api_scopes.iter().any(|s| s == scope),
        }
    }
}

pub fn jwt_secret(env: &Env) -> ApiResult<String> {
    if let Ok(s) = env.secret("JWT_SECRET") {
        let v = s.to_string();
        if !v.is_empty() {
            return Ok(v);
        }
    }
    if let Ok(v) = env.var("JWT_SECRET") {
        let s = v.to_string();
        if !s.is_empty() {
            return Ok(s);
        }
    }
    Err(ApiError::internal("JWT_SECRET is not configured"))
}

fn env_i64(env: &Env, name: &str, default: i64) -> i64 {
    env.var(name)
        .ok()
        .and_then(|v| v.to_string().parse::<i64>().ok())
        .unwrap_or(default)
}

pub fn issue_access_token(env: &Env, username: &str) -> ApiResult<(String, i64)> {
    let secret = jwt_secret(env)?;
    let hours = env_i64(env, "JWT_SESSION_HOURS", 168);
    let now = chrono::Utc::now().timestamp();
    let exp = now + hours * 3600;
    let claims = Claims {
        id: username.to_string(),
        exp,
        iat: now,
        orig_iat: now,
    };
    let token = jwt::encode_hs256(&claims, secret.as_bytes())
        .map_err(|e| ApiError::internal(format!("token sign failed: {e}")))?;
    Ok((token, exp))
}

pub fn verify_access_token(env: &Env, token: &str) -> ApiResult<Claims> {
    let secret = jwt_secret(env)?;
    let claims: Claims = jwt::decode_hs256(token, secret.as_bytes())
        .map_err(|_| ApiError::unauthorized("Authentication required"))?;
    if claims.exp <= chrono::Utc::now().timestamp() {
        return Err(ApiError::unauthorized("Authentication required"));
    }
    Ok(claims)
}

pub fn hash_token(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if getrandom::getrandom(&mut buf).is_err() {
        // Fallback: derive from current time (should never happen in Workers).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("{nanos:032x}");
    }
    hex::encode(buf)
}

pub fn random_uuid() -> String {
    let h = random_hex(16);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
        .chars()
        .enumerate()
        .map(|(i, c)| match (i, c) {
            (12, _) => '4',
            (16, ch) => match ch {
                '8' | '9' | 'a' | 'b' => '8',
                _ => '9',
            },
            _ => c,
        })
        .collect()
}

pub fn hash_password(password: &str) -> ApiResult<String> {
    bcrypt::hash(password, bcrypt::DEFAULT_COST)
        .map_err(|e| ApiError::internal(format!("password hash failed: {e}")))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    if hash.is_empty() {
        return false;
    }
    bcrypt::verify(password, hash).unwrap_or(false)
}

fn row_to_user(row: &Value, role: &str, token_id: Option<i64>, scopes: Vec<String>) -> CurrentUser {
    let disabled = crate::db::bool_of(row, "disabled");
    CurrentUser {
        id: crate::db::i64_of(row, "id"),
        username: crate::db::str_of(row, "username").to_string(),
        display_name: crate::db::str_of(row, "display_name").to_string(),
        email: crate::db::str_of(row, "email").to_string(),
        circle_id: crate::db::i64_of(row, "circle_id"),
        timezone: crate::db::str_of(row, "timezone").to_string(),
        image: crate::db::str_of(row, "image").to_string(),
        role: role.to_string(),
        disabled,
        mfa_enabled: crate::db::bool_of(row, "mfa_enabled"),
        api_token_id: token_id,
        api_scopes: scopes,
    }
}

async fn load_user_by_id(env: &Env, user_id: i64) -> ApiResult<CurrentUser> {
    let db = crate::db::database(env)?;
    let user = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Authentication required"))?;
    let role = first(
        &db,
        "SELECT role FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
        &[json!(user_id), json!(crate::db::i64_of(&user, "circle_id"))],
    )
    .await?
    .and_then(|r| r.get("role").and_then(|v| v.as_str()).map(|s| s.to_string()))
    .unwrap_or_else(|| "member".to_string());
    let u = row_to_user(&user, &role, None, vec![]);
    if u.disabled {
        return Err(ApiError::unauthorized("User account is disabled"));
    }
    Ok(u)
}

async fn load_user_by_username(env: &Env, username: &str) -> ApiResult<CurrentUser> {
    let db = crate::db::database(env)?;
    let user = first(&db, "SELECT * FROM users WHERE username = ?1", &[json!(username)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Authentication required"))?;
    let id = crate::db::i64_of(&user, "id");
    let u = load_user_by_id(env, id).await?;
    Ok(u)
}

async fn load_user_by_api_token(env: &Env, raw: &str) -> ApiResult<CurrentUser> {
    let db = crate::db::database(env)?;
    let prefixed = raw.starts_with(API_TOKEN_PREFIX);
    let lookup = if prefixed { hash_token(raw) } else { raw.to_string() };
    let token = first(&db, "SELECT * FROM api_tokens WHERE token = ?1", &[json!(lookup)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Invalid API token"))?;
    // Tokens created by this Worker always carry the dt_ prefix and are stored hashed.
    if crate::db::str_of(&token, "prefix") == API_TOKEN_PREFIX && !prefixed {
        return Err(ApiError::unauthorized("Invalid API token"));
    }
    if token.get("revoked_at").map(|v| !v.is_null()).unwrap_or(false) {
        return Err(ApiError::unauthorized("API token expired or revoked"));
    }
    if let Some(exp) = token.get("expires_at").and_then(|v| v.as_str()) {
        if let Some(dt) = crate::db::parse_iso(exp) {
            if dt <= chrono::Utc::now() {
                return Err(ApiError::unauthorized("API token expired or revoked"));
            }
        }
    }
    let user_id = crate::db::i64_of(&token, "user_id");
    let mut user = load_user_by_id(env, user_id).await?;

    // Circle-scoped token check.
    if let Some(cid) = crate::db::opt_i64(&token, "circle_id") {
        if cid != user.circle_id {
            return Err(ApiError::forbidden(
                "API token has insufficient scope or this route requires a session",
            )
            .coded("insufficient_scope"));
        }
    }
    let scopes: Vec<String> = token
        .get("scopes")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default();
    user.api_token_id = crate::db::opt_i64(&token, "id");
    user.api_scopes = scopes;

    let _ = crate::db::execute(
        &db,
        "UPDATE api_tokens SET last_used_at = ?1 WHERE id = ?2",
        &[json!(now_iso()), json!(crate::db::i64_of(&token, "id"))],
    )
    .await;

    Ok(user)
}

/// Authenticate the request via `secretkey` header (API token) or Bearer JWT.
/// `scope` is the API-token scope checked when the request uses a token; JWT
/// sessions skip the scope check, matching the Go implementation.
pub async fn authenticate(req: &Request, env: &Env, scope: &str) -> ApiResult<CurrentUser> {
    let headers = req.headers();
    if let Ok(Some(key)) = headers.get("secretkey") {
        if !key.is_empty() {
            let user = load_user_by_api_token(env, &key).await?;
            if !scope.is_empty() && !user.has_scope(scope) {
                return Err(ApiError::forbidden(
                    "API token has insufficient scope or this route requires a session",
                )
                .coded("insufficient_scope"));
            }
            return Ok(user);
        }
    }

    let mut token: Option<String> = None;
    if let Ok(Some(auth)) = headers.get("Authorization") {
        if let Some(rest) = auth.strip_prefix("Bearer ").or_else(|| auth.strip_prefix("bearer ")) {
            token = Some(rest.trim().to_string());
        }
    }
    if token.is_none() {
        if let Ok(url) = req.url() {
            for (k, v) in url.query_pairs() {
                if k == "token" {
                    token = Some(v.to_string());
                    break;
                }
            }
        }
    }
    let token = token.ok_or_else(|| ApiError::unauthorized("Authentication required"))?;
    let claims = verify_access_token(env, &token)?;
    load_user_by_username(env, &claims.id).await
}

/// Extract the target user id for admin impersonation (`X-Impersonate-User-ID`).
pub async fn maybe_impersonated_user(req: &Request, env: &Env, user: &CurrentUser) -> ApiResult<CurrentUser> {
    let header = req
        .headers()
        .get("X-Impersonate-User-ID")
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok());
    match header {
        Some(target) if target != user.id && !user.is_api_token() => {
            // Only admins on the hosted deployment may impersonate; in this port
            // we restrict it to circle admins targeting users in the same circle.
            if user.role != "admin" {
                return Err(ApiError::forbidden("Impersonation requires an admin session"));
            }
            let target_user = load_user_by_id(env, target).await?;
            if target_user.circle_id != user.circle_id {
                return Err(ApiError::forbidden("Target user is not in the same circle"));
            }
            Ok(target_user)
        }
        _ => Ok(user.clone()),
    }
}
