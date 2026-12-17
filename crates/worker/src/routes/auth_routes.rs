use crate::auth::{
    self, issue_access_token, random_hex, random_uuid, verify_password, API_TOKEN_PREFIX,
};
use crate::db::{self, execute, first, now_iso};
use crate::error::{ApiError, ApiResult};
use crate::routes::{auth_user, body_json, i64_field, ok_json, query_param, status_json, str_field};
use serde_json::{json, Value};
use worker::*;

fn valid_username(u: &str) -> bool {
    let len = u.chars().count();
    (4..=20).contains(&len)
        && u.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
}

pub(crate) struct TokenPair {
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    pub(crate) access_expiry_iso: String,
    pub(crate) refresh_expiry_iso: String,
    pub(crate) expire_iso: String,
}

pub(crate) async fn generate_tokens(env: &Env, db: &D1Database, user_id: i64, username: &str, family_id: Option<&str>) -> ApiResult<TokenPair> {
    let (access_token, exp_ts) = issue_access_token(env, username)?;
    let refresh_token = random_hex(32);
    let token_hash = auth::hash_token(&refresh_token);
    let family = family_id.map(|s| s.to_string()).unwrap_or_else(random_uuid);
    let max_hours = env
        .var("JWT_MAX_REFRESH_HOURS")
        .ok()
        .and_then(|v| v.to_string().parse::<i64>().ok())
        .unwrap_or(1440);
    let now = chrono::Utc::now();
    let refresh_exp = now + chrono::Duration::hours(max_hours);
    let access_exp = chrono::DateTime::from_timestamp(exp_ts, 0).unwrap_or(now);
    execute(
        db,
        "INSERT INTO user_sessions (id, user_id, token_hash, family_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        &[
            json!(random_uuid()),
            json!(user_id),
            json!(token_hash),
            json!(family),
            json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            json!(refresh_exp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        ],
    )
    .await?;
    Ok(TokenPair {
        access_token,
        refresh_token,
        access_expiry_iso: access_exp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        refresh_expiry_iso: refresh_exp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        expire_iso: access_exp.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}

pub(crate) fn token_response(p: &TokenPair, user: &Value) -> Value {
    json!({
        "access_token": p.access_token,
        "refresh_token": p.refresh_token,
        "access_token_expiry": p.access_expiry_iso,
        "refresh_token_expiry": p.refresh_expiry_iso,
        "token_type": "Bearer",
        "token": p.access_token,
        "expire": p.expire_iso,
        "user": user,
    })
}

pub async fn signup(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await?;
    let username = str_field(&body, "username").unwrap_or_default();
    let password = str_field(&body, "password").unwrap_or_default();
    let email = str_field(&body, "email").unwrap_or_default();
    let display_name = str_field(&body, "displayName")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| username.clone());
    let timezone = str_field(&body, "timezone").unwrap_or_default();

    if !valid_username(&username) {
        return Err(ApiError::bad_request(
            "Username can only contain lowercase letters (a-z), numbers (0-9), dots (.), and hyphens (-)",
        ));
    }
    if password.len() < 8 || password.len() > 64 {
        return Err(ApiError::bad_request("Password must be 8-64 characters"));
    }
    if !email.contains('@') {
        return Err(ApiError::bad_request("Invalid email"));
    }
    let tz = if timezone.parse::<chrono_tz::Tz>().is_ok() { timezone } else { String::new() };

    let db = db::database(&env)?;
    let exists = first(&db, "SELECT id FROM users WHERE username = ?1 OR (email = ?2 AND email != '')", &[json!(username), json!(email)]).await?;
    if exists.is_some() {
        return Err(ApiError::internal("Error creating user, email already exists or username is taken"));
    }

    let password_hash = auth::hash_password(&password)?;
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO users (display_name, username, email, provider, password, circle_id, timezone, created_at, updated_at) VALUES (?1, ?2, ?3, 0, ?4, 0, ?5, ?6, ?7)",
        &[
            json!(display_name),
            json!(username),
            json!(email),
            json!(password_hash),
            json!(tz),
            json!(now),
            json!(now),
        ],
    )
    .await?;
    let user_id = inserted.last_row_id;

    let invite_code = random_hex(4);
    let circle = execute(
        &db,
        "INSERT INTO circles (name, created_by, created_at, updated_at, invite_code) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[
            json!(format!("{display_name}'s circle")),
            json!(user_id),
            json!(now),
            json!(now),
            json!(invite_code),
        ],
    )
    .await?;
    let circle_id = circle.last_row_id;

    execute(
        &db,
        "INSERT INTO user_circles (user_id, circle_id, role, is_active, created_at, updated_at, points, points_redeemed) VALUES (?1, ?2, 'admin', 1, ?3, ?4, 0, 0)",
        &[json!(user_id), json!(circle_id), json!(now), json!(now)],
    )
    .await?;
    execute(
        &db,
        "UPDATE users SET circle_id = ?1 WHERE id = ?2",
        &[json!(circle_id), json!(user_id)],
    )
    .await?;
    execute(
        &db,
        "INSERT OR IGNORE INTO storage_usages (user_id, circle_id, used_bytes) VALUES (?1, ?2, 0)",
        &[json!(user_id), json!(circle_id)],
    )
    .await?;

    status_json(201, json!({}))
}

pub async fn login(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await?;
    let username = str_field(&body, "username").unwrap_or_default();
    let password = str_field(&body, "password").unwrap_or_default();
    let db = db::database(&env)?;
    let user = first(&db, "SELECT * FROM users WHERE username = ?1", &[json!(username)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Invalid credentials"))?;
    if db::bool_of(&user, "disabled") {
        return Err(ApiError::unauthorized("Invalid credentials"));
    }
    if !verify_password(&password, db::str_of(&user, "password")) {
        return Err(ApiError::unauthorized("Invalid credentials"));
    }
    let user_id = db::i64_of(&user, "id");
    if db::bool_of(&user, "mfa_enabled") {
        let session_token = random_hex(24);
        let now = chrono::Utc::now();
        execute(
            &db,
            "INSERT INTO mfa_sessions (session_token, user_id, auth_method, verified, created_at, expires_at, user_data) VALUES (?1, ?2, 'password', 0, ?3, ?4, ?5)",
            &[
                json!(session_token),
                json!(user_id),
                json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                json!((now + chrono::Duration::minutes(10)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                json!(username),
            ],
        )
        .await?;
        return ok_json(json!({ "mfaRequired": true, "sessionToken": session_token }));
    }
    let pair = generate_tokens(&env, &db, user_id, &username, None).await?;
    ok_json(token_response(&pair, &user))
}

pub async fn refresh(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await?;
    let mut refresh_token = str_field(&body, "refresh_token").unwrap_or_default();
    if refresh_token.is_empty() {
        if let Ok(Some(cookie)) = req.headers().get("Cookie") {
            for part in cookie.split(';') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix("refresh_token=") {
                    refresh_token = v.to_string();
                }
            }
        }
    }
    if refresh_token.is_empty() {
        return Err(ApiError::bad_request("Refresh token required"));
    }
    let db = db::database(&env)?;
    let hash = auth::hash_token(&refresh_token);
    let session = first(&db, "SELECT * FROM user_sessions WHERE token_hash = ?1", &[json!(hash)]).await?
        .ok_or_else(|| ApiError::unauthorized("Invalid or expired refresh token").coded("INVALID_REFRESH_TOKEN"))?;
    if session.get("used_at").map(|v| !v.is_null()).unwrap_or(false) {
        let family = db::str_of(&session, "family_id").to_string();
        execute(&db, "UPDATE user_sessions SET revoked_at = ?1 WHERE family_id = ?2", &[json!(now_iso()), json!(family)]).await?;
        return Err(ApiError::unauthorized("Token reuse detected - please login again").coded("INVALID_REFRESH_TOKEN"));
    }
    if let Some(exp) = session.get("expires_at").and_then(|v| v.as_str()) {
        if let Some(dt) = db::parse_iso(exp) {
            if dt <= chrono::Utc::now() {
                return Err(ApiError::unauthorized("Invalid or expired refresh token").coded("INVALID_REFRESH_TOKEN"));
            }
        }
    }
    if session.get("revoked_at").map(|v| !v.is_null()).unwrap_or(false) {
        return Err(ApiError::unauthorized("Invalid or expired refresh token").coded("INVALID_REFRESH_TOKEN"));
    }
    let user_id = db::i64_of(&session, "user_id");
    let user = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Invalid or expired refresh token"))?;
    if db::bool_of(&user, "disabled") {
        return Err(ApiError::unauthorized("User account is disabled"));
    }
    execute(
        &db,
        "UPDATE user_sessions SET used_at = ?1 WHERE id = ?2",
        &[json!(now_iso()), json!(db::str_of(&session, "id"))],
    )
    .await?;
    let family = db::str_of(&session, "family_id").to_string();
    let username = db::str_of(&user, "username").to_string();
    let pair = generate_tokens(&env, &db, user_id, &username, Some(&family)).await?;
    ok_json(token_response(&pair, &user))
}

pub async fn logout(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let mut refresh_token = str_field(&body, "refresh_token").unwrap_or_default();
    if refresh_token.is_empty() {
        if let Ok(Some(cookie)) = req.headers().get("Cookie") {
            for part in cookie.split(';') {
                if let Some(v) = part.trim().strip_prefix("refresh_token=") {
                    refresh_token = v.to_string();
                }
            }
        }
    }
    if !refresh_token.is_empty() {
        let db = db::database(&env)?;
        let hash = auth::hash_token(&refresh_token);
        let _ = execute(
            &db,
            "UPDATE user_sessions SET revoked_at = ?1 WHERE token_hash = ?2",
            &[json!(now_iso()), json!(hash)],
        )
        .await;
    }
    ok_json(json!({ "message": "Logged out successfully" }))
}

pub async fn revoke_all(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    execute(
        &db,
        "UPDATE user_sessions SET revoked_at = ?1 WHERE user_id = ?2 AND revoked_at IS NULL",
        &[json!(now_iso()), json!(user.id)],
    )
    .await?;
    ok_json(json!({ "message": "All sessions revoked successfully" }))
}

/// POST /api/v1/users/change_password (authenticated)
pub async fn change_password(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let old = str_field(&body, "oldPassword")
        .or_else(|| str_field(&body, "currentPassword"))
        .unwrap_or_default();
    let new = str_field(&body, "newPassword")
        .or_else(|| str_field(&body, "password"))
        .unwrap_or_default();
    if new.len() < 8 || new.len() > 64 {
        return Err(ApiError::bad_request("Password must be 8-64 characters"));
    }
    let row = first(&db, "SELECT password FROM users WHERE id = ?1", &[json!(user.id)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    if !verify_password(&old, db::str_of(&row, "password")) {
        return Err(ApiError::bad_request("Current password is incorrect"));
    }
    let hash = auth::hash_password(&new)?;
    execute(
        &db,
        "UPDATE users SET password = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(hash), json!(now_iso()), json!(user.id)],
    )
    .await?;
    ok_json(json!({ "message": "Password updated successfully" }))
}

/// POST /api/v1/auth/reset — request a password reset token.
pub async fn request_reset(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await?;
    let email = str_field(&body, "email").unwrap_or_default();
    let db = db::database(&env)?;
    if let Some(user) = first(&db, "SELECT id, provider FROM users WHERE email = ?1 AND email != ''", &[json!(email)]).await? {
        if db::i64_of(&user, "provider") != 0 {
            return Err(ApiError::forbidden("User account created with google login. Please login with google"));
        }
        let token = random_hex(24);
        let expires = chrono::Utc::now() + chrono::Duration::hours(1);
        execute(
            &db,
            "INSERT INTO user_password_resets (user_id, email, token, expiration_date) VALUES (?1, ?2, ?3, ?4)",
            &[
                json!(db::i64_of(&user, "id")),
                json!(email),
                json!(token),
                json!(expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
            ],
        )
        .await?;
        crate::email::send_reset_password_email(&env, &email, &token).await?;
    }
    ok_json(json!({}))
}

/// POST /api/v1/auth/password — reset password with token.
pub async fn reset_password(mut req: Request, env: Env) -> ApiResult<Response> {
    let encoded = query_param(&req, "c");
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let mut token = str_field(&body, "token").unwrap_or_default();
    let mut email = String::new();
    if let Some(c) = encoded.filter(|c| !c.is_empty()) {
        let (e, t) = crate::email::decode_email_code(&c)
            .ok_or_else(|| ApiError::bad_request("Invalid code"))?;
        email = e;
        token = t;
    }
    let new_password = str_field(&body, "password")
        .or_else(|| str_field(&body, "newPassword"))
        .unwrap_or_default();
    if new_password.len() < 8 || new_password.len() > 64 {
        return Err(ApiError::bad_request("Password must be 8-64 characters"));
    }
    let db = db::database(&env)?;
    let reset = if email.is_empty() {
        first(
            &db,
            "SELECT * FROM user_password_resets WHERE token = ?1 ORDER BY id DESC LIMIT 1",
            &[json!(token)],
        )
        .await?
    } else {
        first(
            &db,
            "SELECT * FROM user_password_resets WHERE email = ?1 AND token = ?2 ORDER BY id DESC LIMIT 1",
            &[json!(email), json!(token)],
        )
        .await?
    }
    .ok_or_else(|| ApiError::bad_request("Invalid or expired reset token"))?;
    if let Some(exp) = reset.get("expiration_date").and_then(|v| v.as_str()) {
        if let Some(dt) = db::parse_iso(exp) {
            if dt <= chrono::Utc::now() {
                return Err(ApiError::bad_request("Invalid or expired reset token"));
            }
        }
    }
    let hash = auth::hash_password(&new_password)?;
    execute(
        &db,
        "UPDATE users SET password = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(hash), json!(now_iso()), json!(db::i64_of(&reset, "user_id"))],
    )
    .await?;
    execute(&db, "DELETE FROM user_password_resets WHERE id = ?1", &[json!(db::i64_of(&reset, "id"))]).await?;
    ok_json(json!({ "message": "Password updated successfully" }))
}

/// POST /api/v1/auth/login/legacy — old single-token response shape.
pub async fn login_legacy(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await?;
    let username = str_field(&body, "username").unwrap_or_default();
    let password = str_field(&body, "password").unwrap_or_default();
    let db = db::database(&env)?;
    let user = first(&db, "SELECT * FROM users WHERE username = ?1", &[json!(username)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Invalid credentials"))?;
    if db::bool_of(&user, "disabled") || !verify_password(&password, db::str_of(&user, "password")) {
        return Err(ApiError::unauthorized("Invalid credentials"));
    }
    let (token, exp) = issue_access_token(&env, &username)?;
    let expire = chrono::DateTime::from_timestamp(exp, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_default();
    ok_json(json!({
        "code": 200,
        "token": token,
        "expire": expire,
        "id": username,
    }))
}

/// POST /api/v1/auth/mfa/verify — complete a login that required MFA.
pub async fn mfa_verify(mut req: Request, env: Env) -> ApiResult<Response> {
    let body = body_json(&mut req).await?;
    let session_token = str_field(&body, "sessionToken")
        .or_else(|| str_field(&body, "session_token"))
        .unwrap_or_default();
    let code = str_field(&body, "code").unwrap_or_default();
    let db = db::database(&env)?;
    let session = first(
        &db,
        "SELECT * FROM mfa_sessions WHERE session_token = ?1",
        &[json!(session_token)],
    )
    .await?
    .ok_or_else(|| ApiError::unauthorized("Invalid or expired MFA session"))?;
    if db::bool_of(&session, "verified") {
        return Err(ApiError::unauthorized("MFA session already used"));
    }
    if let Some(exp) = session.get("expires_at").and_then(|v| v.as_str()) {
        if let Some(dt) = db::parse_iso(exp) {
            if dt <= chrono::Utc::now() {
                return Err(ApiError::unauthorized("Invalid or expired MFA session"));
            }
        }
    }
    let user_id = db::i64_of(&session, "user_id");
    let user = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("User not found"))?;
    let secret = db::str_of(&user, "mfa_secret").to_string();
    let _ = &secret;
    if !crate::mfa::verify_user_code(&db, user_id, &code).await? {
        return Err(ApiError::bad_request("Invalid MFA code"));
    }
    execute(
        &db,
        "UPDATE mfa_sessions SET verified = 1 WHERE id = ?1",
        &[json!(db::i64_of(&session, "id"))],
    )
    .await?;
    let username = db::str_of(&user, "username").to_string();
    let pair = generate_tokens(&env, &db, user_id, &username, None).await?;
    ok_json(token_response(&pair, &user))
}
