use crate::auth::{self, API_TOKEN_PREFIX, API_TOKEN_SCOPES};
use crate::db::{self, execute, first, now_iso, opt_i64, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{
    auth_user, body_json, i64_field, ok_json, parse_id, require_admin_or_manager, res_json,
    status_json, str_field, circle_member_role,
};
use serde_json::{json, Value};
use worker::*;

pub fn user_json(row: &Value, include_secret: bool) -> Value {
    let mut obj = json!({
        "id": db::i64_of(row, "id"),
        "displayName": db::str_of(row, "display_name"),
        "username": db::str_of(row, "username"),
        "email": db::str_of(row, "email"),
        "provider": db::i64_of(row, "provider"),
        "circleID": db::i64_of(row, "circle_id"),
        "chatID": db::i64_of(row, "chat_id"),
        "image": db::str_of(row, "image"),
        "timezone": db::str_of(row, "timezone"),
        "parentUserId": opt_i64(row, "parent_user_id"),
        "userType": db::i64_of(row, "user_type"),
        "mfaEnabled": db::bool_of(row, "mfa_enabled"),
        "created_at": db::str_of(row, "created_at"),
        "updated_at": db::str_of(row, "updated_at"),
        "disabled": db::bool_of(row, "disabled"),
    });
    if include_secret {
        obj["webhookURL"] = row.get("webhook_url").cloned().unwrap_or(Value::Null);
    }
    obj
}

pub async fn get_all_users(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let rows = query(
        &db,
        "SELECT u.* FROM users u JOIN user_circles uc ON uc.user_id = u.id WHERE uc.circle_id = ?1 AND uc.is_active = 1 ORDER BY u.id",
        &[json!(user.circle_id)],
    )
    .await?;
    let users: Vec<Value> = rows.iter().map(|r| user_json(r, false)).collect();
    res_json(Value::Array(users))
}

pub async fn get_profile(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(
        &db,
        "SELECT u.*, c.webhook_url AS webhook_url FROM users u LEFT JOIN circles c ON c.id = u.circle_id WHERE u.id = ?1",
        &[json!(user.id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("User not found"))?;
    res_json(user_json(&row, true))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn clean_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

pub fn validate_user_image(image: &str, user_id: i64) -> Result<String, String> {
    if image.is_empty() {
        return Ok(String::new());
    }
    if image.starts_with("http://") || image.starts_with("https://") {
        if image.chars().any(|c| c.is_whitespace()) || image.contains('"') {
            return Err("Invalid image URL".into());
        }
        return Ok(image.to_string());
    }
    let mut key = image.split(['?', '#']).next().unwrap_or("").to_string();
    key = clean_path(&key);
    if let Some(idx) = key.find("profiles/") {
        if idx > 0 {
            key = key[idx..].to_string();
        }
    }
    if !key.starts_with(&format!("profiles/{user_id}/")) {
        return Err("Invalid image: must be an http(s) URL or your own profile photo path".into());
    }
    Ok(key)
}

pub async fn update_user(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let mut sets: Vec<&str> = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    if let Some(v) = body.get("displayName").and_then(|v| v.as_str()) {
        params.push(json!(html_escape(v)));
        sets.push("display_name = ?");
    }
    if let Some(v) = body.get("chatID").and_then(|v| v.as_i64()) {
        params.push(json!(v));
        sets.push("chat_id = ?");
    }
    if let Some(v) = body.get("image").and_then(|v| v.as_str()) {
        let img = validate_user_image(v, user.id).map_err(ApiError::bad_request)?;
        params.push(json!(img));
        sets.push("image = ?");
    }
    if let Some(v) = body.get("timezone").and_then(|v| v.as_str()) {
        if v.parse::<chrono_tz::Tz>().is_err() {
            return Err(ApiError::bad_request("Invalid timezone"));
        }
        params.push(json!(v));
        sets.push("timezone = ?");
    }
    if sets.is_empty() {
        let row = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user.id)]).await?;
        return res_json(row.map(|r| user_json(&r, false)).unwrap_or(Value::Null));
    }
    let mut sql = format!("UPDATE users SET {}, updated_at = ?{} WHERE id = ?{}", sets.join(", "), sets.len() + 1, sets.len() + 2);
    let _ = &mut sql;
    params.push(json!(now_iso()));
    params.push(json!(user.id));
    let placeholders: Vec<String> = sets
        .iter()
        .enumerate()
        .map(|(i, clause)| format!("{} ?{}", clause.split(" = ").next().unwrap_or(""), i + 1))
        .collect();
    let sql = format!(
        "UPDATE users SET {}, updated_at = ?{} WHERE id = ?{}",
        placeholders.join(", "),
        sets.len() + 1,
        sets.len() + 2
    );
    execute(&db, &sql, &params).await?;
    let row = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user.id)]).await?;
    res_json(row.map(|r| user_json(&r, false)).unwrap_or(Value::Null))
}

pub async fn create_token(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    let scopes: Vec<String> = body
        .get("scopes")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let expires_at = str_field(&body, "expiresAt");
    let circle_id = i64_field(&body, "circleId");

    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    if scopes.is_empty()
        || scopes.iter().any(|s| !API_TOKEN_SCOPES.contains(&s.as_str()))
    {
        return Err(ApiError::bad_request(
            "Explicit valid scopes, a future expiresAt, and an accessible circleId are required",
        ));
    }
    let Some(exp) = expires_at.as_deref().and_then(db::parse_iso) else {
        return Err(ApiError::bad_request(
            "Explicit valid scopes, a future expiresAt, and an accessible circleId are required",
        ));
    };
    if exp <= chrono::Utc::now() {
        return Err(ApiError::bad_request(
            "Explicit valid scopes, a future expiresAt, and an accessible circleId are required",
        ));
    }
    if let Some(cid) = circle_id {
        if cid != user.circle_id {
            return Err(ApiError::bad_request(
                "Explicit valid scopes, a future expiresAt, and an accessible circleId are required",
            ));
        }
    }

    let body_hex = auth::random_hex(24);
    let full = format!("{API_TOKEN_PREFIX}{body_hex}");
    let hash = auth::hash_token(&full);
    let suffix = &body_hex[body_hex.len() - 4..];
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO api_tokens (name, user_id, token, prefix, suffix, created_at, scopes, expires_at, circle_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        &[
            json!(name),
            json!(user.id),
            json!(hash),
            json!(API_TOKEN_PREFIX),
            json!(suffix),
            json!(now),
            json!(serde_json::to_string(&scopes)?.to_string()),
            json!(expires_at),
            json!(circle_id),
        ],
    )
    .await?;
    res_json(json!({
        "id": inserted.last_row_id,
        "name": name,
        "userId": user.id,
        "token": full,
        "prefix": API_TOKEN_PREFIX,
        "scopes": scopes,
        "expiresAt": expires_at,
        "circleId": circle_id,
        "createdAt": now,
    }))
}

fn api_token_json(row: &Value) -> Value {
    let scopes: Vec<String> = row
        .get("scopes")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let prefix = db::opt_str(row, "prefix");
    let suffix = db::opt_str(row, "suffix");
    let masked = match (prefix, suffix) {
        (Some(p), Some(s)) => Some(format!("{p}********{s}")),
        _ => None,
    };
    json!({
        "id": db::i64_of(row, "id"),
        "name": db::str_of(row, "name"),
        "userId": db::i64_of(row, "user_id"),
        "scopes": scopes,
        "expiresAt": row.get("expires_at").cloned().unwrap_or(Value::Null),
        "revokedAt": row.get("revoked_at").cloned().unwrap_or(Value::Null),
        "lastUsedAt": row.get("last_used_at").cloned().unwrap_or(Value::Null),
        "circleId": row.get("circle_id").cloned().unwrap_or(Value::Null),
        "maskedToken": masked,
        "createdAt": db::str_of(row, "created_at"),
    })
}

pub async fn list_tokens(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let rows = query(&db, "SELECT * FROM api_tokens WHERE user_id = ?1 ORDER BY id DESC", &[json!(user.id)]).await?;
    res_json(Value::Array(rows.iter().map(api_token_json).collect()))
}

pub async fn update_token(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let token_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let scopes: Option<Vec<String>> = body
        .get("scopes")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect());
    if let Some(sc) = &scopes {
        if sc.is_empty() || sc.iter().any(|s| !API_TOKEN_SCOPES.contains(&s.as_str())) {
            return Err(ApiError::bad_request("Invalid scopes"));
        }
    }
    let expires_at = body.get("expiresAt").cloned();
    let circle_id = body.get("circleId").cloned();
    let res = execute(
        &db,
        "UPDATE api_tokens SET scopes = COALESCE(?1, scopes), expires_at = COALESCE(?2, expires_at), circle_id = COALESCE(?3, circle_id) WHERE id = ?4 AND user_id = ?5 AND revoked_at IS NULL",
        &[
            json!(scopes.as_ref().map(|s| serde_json::to_string(s).unwrap_or_default())),
            expires_at.unwrap_or(Value::Null),
            circle_id.unwrap_or(Value::Null),
            json!(token_id),
            json!(user.id),
        ],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Token not found"));
    }
    ok_json(json!({}))
}

pub async fn delete_token(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let token_id = parse_id(id)?;
    execute(
        &db,
        "DELETE FROM api_tokens WHERE id = ?1 AND user_id = ?2",
        &[json!(token_id), json!(user.id)],
    )
    .await?;
    ok_json(json!({}))
}

pub fn token_scopes() -> ApiResult<Response> {
    ok_json(json!({ "res": API_TOKEN_SCOPES }))
}

pub async fn set_webhook(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let url = str_field(&body, "webhookURL").or_else(|| str_field(&body, "webhook_url"));
    if let Some(u) = &url {
        if !u.is_empty() && !(u.starts_with("http://") || u.starts_with("https://")) {
            return Err(ApiError::bad_request("Invalid webhook URL"));
        }
    }
    execute(
        &db,
        "UPDATE circles SET webhook_url = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(url), json!(now_iso()), json!(user.circle_id)],
    )
    .await?;
    ok_json(json!({}))
}

pub async fn update_target(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let kind = i64_field(&body, "type").unwrap_or(0);
    let target = str_field(&body, "target_id")
        .or_else(|| str_field(&body, "targetId"))
        .unwrap_or_default();
    if kind == 0 || target.is_empty() {
        execute(&db, "DELETE FROM user_notification_targets WHERE user_id = ?1", &[json!(user.id)]).await?;
    } else {
        execute(
            &db,
            "INSERT INTO user_notification_targets (user_id, type, target_id, created_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(user_id, type) DO UPDATE SET target_id = excluded.target_id",
            &[json!(user.id), json!(kind), json!(target), json!(now_iso())],
        )
        .await?;
        execute(
            &db,
            "UPDATE users SET chat_id = CASE WHEN ?1 = 1 THEN CAST(?2 AS INTEGER) ELSE chat_id END WHERE id = ?3",
            &[json!(kind), json!(target), json!(user.id)],
        )
        .await?;
    }
    ok_json(json!({}))
}

const DEFAULT_PROFILES: &[(&str, &[(&str, bool)])] = &[
    ("balanced", &[("dueDate", true), ("completion", true), ("nagging", false), ("preDue", true), ("digest", false), ("assignment", true)]),
    ("planner", &[("dueDate", true), ("completion", true), ("nagging", true), ("preDue", true), ("digest", true), ("assignment", true)]),
    ("just_in_time", &[("dueDate", true), ("completion", false), ("nagging", false), ("preDue", false), ("digest", false), ("assignment", false)]),
    ("persistent", &[("dueDate", true), ("completion", true), ("nagging", true), ("preDue", true), ("digest", true), ("assignment", true)]),
    ("quiet", &[("dueDate", false), ("completion", false), ("nagging", false), ("preDue", false), ("digest", false), ("assignment", false)]),
    ("custom", &[("dueDate", false), ("completion", false), ("nagging", false), ("preDue", false), ("digest", false), ("assignment", false)]),
];

fn effective_preference(profile: &str, overrides: &Value) -> Value {
    let defaults = DEFAULT_PROFILES
        .iter()
        .find(|(p, _)| *p == profile)
        .map(|(_, d)| *d)
        .unwrap_or(DEFAULT_PROFILES[0].1);
    let mut map = serde_json::Map::new();
    for (k, v) in defaults {
        let val = overrides.get(*k).and_then(|x| x.as_bool()).unwrap_or(*v);
        map.insert(k.to_string(), json!(val));
    }
    Value::Object(map)
}

pub async fn get_notification_prefs(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(
        &db,
        "SELECT * FROM user_notification_preferences WHERE user_id = ?1",
        &[json!(user.id)],
    )
    .await?;
    let profile = row.as_ref().map(|r| db::str_of(r, "profile").to_string()).unwrap_or_else(|| "balanced".into());
    let overrides: Value = row
        .as_ref()
        .and_then(|r| r.get("overrides"))
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    let digest_hour = row.as_ref().map(|r| db::i64_of(r, "digest_hour")).unwrap_or(8);
    ok_json(json!({
        "profile": profile,
        "overrides": overrides,
        "digestHour": digest_hour,
        "effective": effective_preference(&profile, &overrides),
    }))
}

pub async fn update_notification_prefs(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let profile = str_field(&body, "profile").unwrap_or_else(|| "balanced".into());
    if !DEFAULT_PROFILES.iter().any(|(p, _)| *p == profile) {
        return Err(ApiError::bad_request("Invalid request: invalid profile"));
    }
    let overrides = body.get("overrides").cloned().unwrap_or_else(|| json!({}));
    let digest_hour = i64_field(&body, "digestHour").unwrap_or(8);
    if !(0..=23).contains(&digest_hour) {
        return Err(ApiError::bad_request("Invalid request: digestHour must be 0-23"));
    }
    execute(
        &db,
        "INSERT INTO user_notification_preferences (user_id, profile, overrides, digest_hour, updated_at) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(user_id) DO UPDATE SET profile = excluded.profile, overrides = excluded.overrides, digest_hour = excluded.digest_hour, updated_at = excluded.updated_at",
        &[
            json!(user.id),
            json!(profile),
            json!(overrides.to_string()),
            json!(digest_hour),
            json!(now_iso()),
        ],
    )
    .await?;
    ok_json(json!({
        "profile": profile,
        "overrides": overrides,
        "digestHour": digest_hour,
        "effective": effective_preference(&profile, &overrides),
    }))
}

pub async fn storage_usage(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(&db, "SELECT * FROM storage_usages WHERE user_id = ?1", &[json!(user.id)]).await?;
    let used = row.as_ref().map(|r| db::i64_of(r, "used_bytes")).unwrap_or(0);
    let limit = 200 * 1024 * 1024i64;
    ok_json(json!({
        "usedBytes": used,
        "limitBytes": limit,
        "remainingBytes": (limit - used).max(0),
    }))
}

pub async fn mfa_status(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(&db, "SELECT mfa_enabled, mfa_secret FROM users WHERE id = ?1", &[json!(user.id)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    ok_json(json!({
        "enabled": db::bool_of(&row, "mfa_enabled"),
        "setupRequired": !db::bool_of(&row, "mfa_enabled"),
    }))
}

pub async fn mfa_setup(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(&db, "SELECT mfa_enabled FROM users WHERE id = ?1", &[json!(user.id)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    if db::bool_of(&row, "mfa_enabled") {
        return Err(ApiError::bad_request("MFA is already enabled"));
    }
    let secret = crate::totp::generate_secret();
    let backup_codes = crate::mfa::generate_backup_codes(8);
    execute(
        &db,
        "UPDATE users SET mfa_secret = ?1, mfa_backup_codes = ?2, updated_at = ?3 WHERE id = ?4",
        &[
            json!(secret),
            json!(json!(backup_codes).to_string()),
            json!(now_iso()),
            json!(user.id),
        ],
    )
    .await?;
    let issuer = "Donetick";
    let label_raw = if user.email.is_empty() { user.username.clone() } else { user.email.clone() };
    let label = format!("{}:{}", urlencode(issuer), urlencode(&label_raw));
    ok_json(json!({
        "secret": secret,
        "qrCodeUrl": format!("otpauth://totp/{label}?secret={secret}&issuer={issuer}"),
        "backupCodes": backup_codes,
    }))
}

fn urlencode(s: &str) -> String {
    crate::httpc::url_encode(s).replace('+', "%20")
}

pub async fn mfa_confirm(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let code = str_field(&body, "code").unwrap_or_default();
    let row = first(
        &db,
        "SELECT mfa_secret, mfa_backup_codes, mfa_enabled FROM users WHERE id = ?1",
        &[json!(user.id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("User not found"))?;
    if db::bool_of(&row, "mfa_enabled") {
        return Err(ApiError::bad_request("MFA is already enabled"));
    }
    let secret = str_field(&body, "secret")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| db::str_of(&row, "mfa_secret").to_string());
    if secret.is_empty() {
        return Err(ApiError::bad_request("Invalid request"));
    }
    if !crate::totp::verify_totp(&secret, &code) {
        return Err(ApiError::bad_request("Invalid verification code"));
    }
    let backup_codes: Vec<String> = body
        .get("backupCodes")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    let backup_json = if backup_codes.is_empty() {
        let existing = db::str_of(&row, "mfa_backup_codes").to_string();
        if existing.is_empty() || existing == "[]" {
            json!(crate::mfa::generate_backup_codes(8)).to_string()
        } else {
            existing
        }
    } else {
        json!(backup_codes).to_string()
    };
    execute(
        &db,
        "UPDATE users SET mfa_secret = ?1, mfa_backup_codes = ?2, mfa_recovery_codes_used = '[]', mfa_enabled = 1, updated_at = ?3 WHERE id = ?4",
        &[json!(secret), json!(backup_json), json!(now_iso()), json!(user.id)],
    )
    .await?;
    ok_json(json!({ "message": "MFA enabled successfully" }))
}

pub async fn mfa_disable(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let code = str_field(&body, "code").unwrap_or_default();
    let row = first(&db, "SELECT mfa_enabled FROM users WHERE id = ?1", &[json!(user.id)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    if !db::bool_of(&row, "mfa_enabled") {
        return Err(ApiError::bad_request("MFA is not enabled"));
    }
    if !crate::mfa::verify_user_code(&db, user.id, &code).await? {
        return Err(ApiError::bad_request("Invalid verification code"));
    }
    execute(
        &db,
        "UPDATE users SET mfa_enabled = 0, mfa_secret = '', mfa_backup_codes = '', mfa_recovery_codes_used = '[]', updated_at = ?1 WHERE id = ?2",
        &[json!(now_iso()), json!(user.id)],
    )
    .await?;
    ok_json(json!({ "message": "MFA disabled successfully" }))
}

pub async fn profile_photo(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let form = req.form_data().await.map_err(|e| ApiError::bad_request(format!("Invalid file: {e}")))?;
    let file = match form.get("file") {
        Some(FormEntry::File(f)) => f,
        _ => return Err(ApiError::bad_request("Invalid file")),
    };
    let name = file.name();
    let ext = match name.rfind('.') {
        Some(idx) => name[idx..].to_ascii_lowercase(),
        None => return Err(ApiError::bad_request("Invalid file extension")),
    };
    if ext != ".jpg" && ext != ".jpeg" && ext != ".png" {
        return Err(ApiError::bad_request("Invalid file extension"));
    }
    let content_type = if ext == ".png" { "image/png" } else { "image/jpeg" };
    let bytes = file.bytes().await.map_err(|e| ApiError::internal(e.to_string()))?;
    if bytes.is_empty() {
        return Err(ApiError::bad_request("Invalid file"));
    }
    if bytes.len() > 10 * 1024 * 1024 {
        return Err(ApiError::bad_request("File is too large (max 10 MB)"));
    }
    let key = format!("profiles/{}/{}{}", user.id, auth::random_uuid(), ext);
    let bucket = env.bucket("ASSETS").map_err(|e| ApiError::internal(format!("R2 binding ASSETS: {e}")))?;
    bucket
        .put(&key, bytes.clone())
        .http_metadata(HttpMetadata {
            content_type: Some(content_type.to_string()),
            ..Default::default()
        })
        .execute()
        .await
        .map_err(|e| ApiError::internal(format!("R2 upload failed: {e}")))?;
    let photo_url = format!("/api/v1/assets/{key}");
    let current = first(&db, "SELECT image FROM users WHERE id = ?1", &[json!(user.id)]).await?;
    if let Some(prev) = current.as_ref().map(|r| db::str_of(r, "image").to_string()) {
        if !prev.is_empty() {
            if let Some(prev_key) = previous_profile_key(&prev, user.id) {
                let _ = bucket.delete(&prev_key).await;
            }
        }
    }
    execute(
        &db,
        "UPDATE users SET image = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(photo_url), json!(now_iso()), json!(user.id)],
    )
    .await?;
    ok_json(json!({ "sign": photo_url }))
}

fn previous_profile_key(image: &str, user_id: i64) -> Option<String> {
    let own_prefix = format!("profiles/{user_id}/");
    let key = if image.starts_with("http://") || image.starts_with("https://") {
        let path = image.split(['?', '#']).next().unwrap_or("");
        let idx = path.find(&format!("/{own_prefix}"))?;
        path[idx + 1..].to_string()
    } else {
        image.split(['?', '#']).next().unwrap_or("").to_string()
    };
    let mut key = key;
    if let Some(idx) = key.find("profiles/") {
        if idx > 0 {
            key = key[idx..].to_string();
        }
    }
    let clean = clean_path(&key);
    if clean == key && clean.starts_with(&own_prefix) {
        Some(clean)
    } else {
        None
    }
}

pub async fn delete_check(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let owned = first(
        &db,
        "SELECT COUNT(*) AS c FROM user_circles WHERE circle_id = ?1 AND role = 'admin' AND user_id = ?2",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    let members = first(
        &db,
        "SELECT COUNT(*) AS c FROM user_circles WHERE circle_id = ?1 AND user_id != ?2 AND is_active = 1",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    ok_json(json!({
        "canDelete": true,
        "isAdmin": owned.as_ref().map(|r| db::i64_of(r, "c")).unwrap_or(0) > 0,
        "otherMembers": members.as_ref().map(|r| db::i64_of(r, "c")).unwrap_or(0),
    }))
}

pub async fn delete_account(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let password = str_field(&body, "password").unwrap_or_default();
    let row = first(&db, "SELECT password FROM users WHERE id = ?1", &[json!(user.id)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    if !auth::verify_password(&password, db::str_of(&row, "password")) {
        return Err(ApiError::bad_request("Invalid password"));
    }
    execute(&db, "DELETE FROM user_sessions WHERE user_id = ?1", &[json!(user.id)]).await?;
    execute(&db, "DELETE FROM api_tokens WHERE user_id = ?1", &[json!(user.id)]).await?;
    execute(&db, "DELETE FROM user_circles WHERE user_id = ?1", &[json!(user.id)]).await?;
    execute(&db, "DELETE FROM users WHERE id = ?1", &[json!(user.id)]).await?;
    ok_json(json!({ "message": "Account deleted" }))
}

pub async fn list_subaccounts(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM users WHERE parent_user_id = ?1 ORDER BY id",
        &[json!(user.id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(|r| user_json(r, false)).collect()))
}

pub async fn create_subaccount(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let username = str_field(&body, "username").unwrap_or_default();
    let display_name = str_field(&body, "displayName").filter(|s| !s.is_empty()).unwrap_or_else(|| username.clone());
    let password = str_field(&body, "password").unwrap_or_default();
    if username.len() < 4 || username.len() > 20 || password.len() < 8 || password.len() > 64 {
        return Err(ApiError::bad_request("Invalid request"));
    }
    let exists = first(&db, "SELECT id FROM users WHERE username = ?1", &[json!(username)]).await?;
    if exists.is_some() {
        return Err(ApiError::conflict("Username is taken"));
    }
    let hash = auth::hash_password(&password)?;
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO users (display_name, username, email, provider, password, circle_id, parent_user_id, user_type, created_at, updated_at) VALUES (?1, ?2, '', 0, ?3, ?4, ?5, 1, ?6, ?7)",
        &[
            json!(display_name),
            json!(username),
            json!(hash),
            json!(user.circle_id),
            json!(user.id),
            json!(now),
            json!(now),
        ],
    )
    .await?;
    let child_id = inserted.last_row_id;
    execute(
        &db,
        "INSERT INTO user_circles (user_id, circle_id, role, is_active, created_at, updated_at) VALUES (?1, ?2, 'member', 1, ?3, ?4)",
        &[json!(child_id), json!(user.circle_id), json!(now), json!(now)],
    )
    .await?;
    execute(
        &db,
        "INSERT OR IGNORE INTO storage_usages (user_id, circle_id, used_bytes) VALUES (?1, ?2, 0)",
        &[json!(child_id), json!(user.circle_id)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(child_id)]).await?;
    status_json(201, json!({ "res": row.map(|r| user_json(&r, false)).unwrap_or(Value::Null) }))
}

pub async fn update_subaccount_password(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let child_id = i64_field(&body, "userId").or_else(|| i64_field(&body, "id")).unwrap_or(0);
    let password = str_field(&body, "password").unwrap_or_default();
    if password.len() < 8 || password.len() > 64 {
        return Err(ApiError::bad_request("Password must be 8-64 characters"));
    }
    let hash = auth::hash_password(&password)?;
    let res = execute(
        &db,
        "UPDATE users SET password = ?1, updated_at = ?2 WHERE id = ?3 AND parent_user_id = ?4",
        &[json!(hash), json!(now_iso()), json!(child_id), json!(user.id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Subaccount not found"));
    }
    ok_json(json!({}))
}

pub async fn delete_subaccount(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let child_id = parse_id(id)?;
    let res = execute(
        &db,
        "DELETE FROM users WHERE id = ?1 AND parent_user_id = ?2",
        &[json!(child_id), json!(user.id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Subaccount not found"));
    }
    ok_json(json!({}))
}

/// GET /api/v1/users/:id — helper for circle member lookups.
pub async fn get_user(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let target = parse_id(id)?;
    let row = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(target)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    let same_circle = opt_i64(&row, "circle_id") == Some(user.circle_id);
    if !same_circle && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("User is not in your circle"));
    }
    res_json(user_json(&row, false))
}

pub async fn user_role(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let role = circle_member_role(&db, user.id, user.circle_id).await?;
    ok_json(json!({ "role": role }))
}
