pub mod auth_routes;
pub mod bridge;
pub mod chores;
pub mod circles;
pub mod extras;
pub mod integrations;
pub mod mcp;
pub mod misc;
pub mod oauth;
pub mod payments;
pub mod realtime;
pub mod resource;
pub mod rewards;
pub mod static_routes;
pub mod storage;
pub mod things;
pub mod users;

use crate::auth::{self, CurrentUser};
use crate::db;
use crate::error::{ApiError, ApiResult};
use serde_json::{json, Value};
use worker::*;

pub fn ok_json(v: Value) -> ApiResult<Response> {
    Ok(Response::from_json(&v)?.with_status(200))
}

pub fn status_json(status: u16, v: Value) -> ApiResult<Response> {
    Ok(Response::from_json(&v)?.with_status(status))
}

pub fn empty_json() -> ApiResult<Response> {
    status_json(200, json!({}))
}

pub fn parse_id(s: &str) -> ApiResult<i64> {
    s.parse::<i64>().map_err(|_| ApiError::bad_request("Invalid ID"))
}

pub async fn body_json(req: &mut Request) -> ApiResult<Value> {
    let text = req.text().await?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).map_err(|e| ApiError::bad_request(format!("Invalid request: {e}")))
}

pub async fn auth_user(req: &Request, env: &Env, scope: &str) -> ApiResult<(CurrentUser, D1Database)> {
    let user = auth::authenticate(req, env, scope).await?;
    let user = auth::maybe_impersonated_user(req, env, &user).await?;
    let db = db::database(env)?;
    Ok((user, db))
}

pub fn require_admin_or_manager(user: &CurrentUser) -> ApiResult<()> {
    if user.is_admin_or_manager() {
        Ok(())
    } else {
        Err(ApiError::forbidden("Only admins or managers can perform this action"))
    }
}

pub fn field<'a>(v: &'a Value, key: &str) -> &'a Value {
    v.get(key).unwrap_or(&Value::Null)
}

pub fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())
}

pub fn i64_field(v: &Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
}

pub fn bool_field(v: &Value, key: &str) -> Option<bool> {
    v.get(key).and_then(|x| x.as_bool())
}

pub fn query_param(req: &Request, key: &str) -> Option<String> {
    req.url()
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.to_string()))
}

pub async fn circle_member_role(db: &D1Database, user_id: i64, circle_id: i64) -> ApiResult<String> {
    let row = db::first(
        db,
        "SELECT role FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
        &[json!(user_id), json!(circle_id)],
    )
    .await?;
    Ok(row
        .and_then(|r| r.get("role").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| "member".to_string()))
}

pub async fn is_circle_admin(db: &D1Database, user_id: i64, circle_id: i64) -> ApiResult<bool> {
    let role = circle_member_role(db, user_id, circle_id).await?;
    Ok(role == "admin" || role == "manager")
}

pub fn hash_default(input: &str) -> String {
    auth::hash_token(input)
}

/// Standard success envelope used by several endpoints: `{"res": ...}`.
pub fn res_json(v: Value) -> ApiResult<Response> {
    ok_json(json!({ "res": v }))
}
