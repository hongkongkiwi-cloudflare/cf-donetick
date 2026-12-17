use crate::bridge::{self, BridgeClient};
use crate::error::{ApiError, ApiResult};
use crate::routes::{auth_user, body_json, circle_member_role, str_field};
use serde_json::json;
use worker::*;

async fn require_admin(req: &Request, env: &Env) -> ApiResult<(crate::auth::CurrentUser, D1Database)> {
    let (user, db) = auth_user(req, env, "profile:read").await?;
    let role = circle_member_role(&db, user.id, user.circle_id).await?;
    if role != "admin" {
        return Err(ApiError::forbidden(
            "only a circle administrator can manage Bridge settings",
        ));
    }
    Ok((user, db))
}

async fn error_response(e: ApiError, prefix: Option<&str>) -> ApiResult<Response> {
    let mut body = json!({ "connected": false, "code": e.code.clone().unwrap_or_else(|| "INTERNAL".into()) });
    if let Some(p) = prefix {
        body["error"] = json!(p);
    }
    Ok(Response::from_json(&body)?.with_status(e.status))
}

pub async fn get_status(req: Request, env: Env) -> ApiResult<Response> {
    let (_user, db) = require_admin(&req, &env).await?;
    let Some(client) = bridge::active_client(&env, &db).await? else {
        return Ok(Response::from_json(&json!({ "connected": false, "code": "DISABLED" }))?);
    };
    match client.instance_status().await {
        Ok(st) => Ok(Response::from_json(&bridge::status_response(&st))?.with_status(200)),
        Err(e) => error_response(e, None).await,
    }
}

pub async fn connect(mut req: Request, env: Env) -> ApiResult<Response> {
    let (_user, db) = require_admin(&req, &env).await?;
    let body = body_json(&mut req).await?;
    let base_url = str_field(&body, "baseUrl").unwrap_or_default();
    let instance_id = str_field(&body, "instanceId").unwrap_or_default();
    let instance_token = str_field(&body, "instanceToken").unwrap_or_default();
    if base_url.is_empty() || instance_id.is_empty() || instance_token.is_empty() {
        return Err(ApiError::bad_request("invalid request payload"));
    }
    let timeout_seconds = env
        .var("BRIDGE_TIMEOUT_SECONDS")
        .ok()
        .and_then(|v| v.to_string().parse::<i64>().ok())
        .unwrap_or(15);
    let trial = BridgeClient {
        base_url: base_url.clone(),
        instance_id: instance_id.clone(),
        instance_token: instance_token.clone(),
        timeout_seconds,
    };
    let st = match trial.instance_status().await {
        Ok(st) => st,
        Err(e) => return error_response(e, Some("unable to connect to Bridge")).await,
    };
    bridge::save_settings(&env, &db, &base_url, &instance_id, &instance_token).await?;
    Ok(Response::from_json(&bridge::status_response(&st))?.with_status(200))
}

pub async fn rotate(req: Request, env: Env) -> ApiResult<Response> {
    // Core cannot rotate an instance token itself. The admin pastes a new token
    // from Bridge, so re-validate and re-save it the same way as connect.
    connect(req, env).await
}

pub async fn disconnect(req: Request, env: Env) -> ApiResult<Response> {
    let (_user, db) = require_admin(&req, &env).await?;
    bridge::clear_settings(&db).await?;
    Ok(Response::from_json(&json!({ "connected": false }))?.with_status(200))
}
