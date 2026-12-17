use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{
    auth_user, body_json, circles, i64_field, ok_json, parse_id, res_json, str_field,
};
use serde_json::{json, Value};
use worker::*;

fn reward_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "circleId": db::i64_of(r, "circle_id"),
        "name": db::str_of(r, "name"),
        "description": db::str_of(r, "description"),
        "pointsCost": db::i64_of(r, "points_cost"),
        "isActive": db::bool_of(r, "is_active"),
        "autoApprove": db::bool_of(r, "auto_approve"),
        "createdBy": db::i64_of(r, "created_by"),
        "createdAt": db::str_of(r, "created_at"),
        "updatedAt": r.get("updated_at").cloned().unwrap_or(Value::Null),
    })
}

fn redemption_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "rewardId": db::i64_of(r, "reward_id"),
        "circleId": db::i64_of(r, "circle_id"),
        "userId": db::i64_of(r, "user_id"),
        "rewardName": db::str_of(r, "reward_name"),
        "pointsCost": db::i64_of(r, "points_cost"),
        "status": db::i64_of(r, "status"),
        "note": r.get("note").cloned().unwrap_or(Value::Null),
        "requestedAt": db::str_of(r, "requested_at"),
        "resolvedAt": r.get("resolved_at").cloned().unwrap_or(Value::Null),
        "resolvedBy": r.get("resolved_by").cloned().unwrap_or(Value::Null),
    })
}

pub async fn get_rewards(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "rewards:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM rewards WHERE circle_id = ?1 ORDER BY id",
        &[json!(user.circle_id)],
    )
    .await?;
    ok_json(Value::Array(rows.iter().map(reward_json).collect()))
}

pub async fn create_reward(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "rewards:write").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("Only admins or managers can create rewards"));
    }
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    let points_cost = i64_field(&body, "pointsCost").unwrap_or(0);
    if name.is_empty() || points_cost <= 0 {
        return Err(ApiError::bad_request("Invalid request: name and positive pointsCost are required"));
    }
    let description = str_field(&body, "description").unwrap_or_default();
    let is_active = body.get("isActive").and_then(|v| v.as_bool()).unwrap_or(true);
    let auto_approve = body.get("autoApprove").and_then(|v| v.as_bool()).unwrap_or(false);
    let inserted = execute(
        &db,
        "INSERT INTO rewards (circle_id, name, description, points_cost, is_active, auto_approve, created_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        &[
            json!(user.circle_id),
            json!(name),
            json!(description),
            json!(points_cost),
            db::int_bool(is_active),
            db::int_bool(auto_approve),
            json!(user.id),
            json!(now_iso()),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM rewards WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    res_json(row.as_ref().map(reward_json).unwrap_or(Value::Null))
}

pub async fn update_reward(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "rewards:write").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("Only admins or managers can update rewards"));
    }
    let reward_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let existing = first(
        &db,
        "SELECT * FROM rewards WHERE id = ?1 AND circle_id = ?2",
        &[json!(reward_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Reward not found"))?;
    execute(
        &db,
        "UPDATE rewards SET name = COALESCE(?1, name), description = COALESCE(?2, description), points_cost = COALESCE(?3, points_cost), is_active = COALESCE(?4, is_active), auto_approve = COALESCE(?5, auto_approve), updated_at = ?6 WHERE id = ?7",
        &[
            json!(str_field(&body, "name")),
            json!(str_field(&body, "description")),
            json!(i64_field(&body, "pointsCost")),
            json!(body.get("isActive").and_then(|v| v.as_bool()).map(|b| if b { 1 } else { 0 })),
            json!(body.get("autoApprove").and_then(|v| v.as_bool()).map(|b| if b { 1 } else { 0 })),
            json!(now_iso()),
            json!(reward_id),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM rewards WHERE id = ?1", &[json!(reward_id)]).await?;
    let _ = existing;
    res_json(row.as_ref().map(reward_json).unwrap_or(Value::Null))
}

pub async fn delete_reward(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "rewards:delete").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("Only admins or managers can delete rewards"));
    }
    let reward_id = parse_id(id)?;
    let res = execute(
        &db,
        "DELETE FROM rewards WHERE id = ?1 AND circle_id = ?2",
        &[json!(reward_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Reward not found"));
    }
    ok_json(json!({ "message": "Reward deleted successfully" }))
}

pub async fn redeem_reward(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "rewards:redeem").await?;
    let reward_id = parse_id(id)?;
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let reward = first(
        &db,
        "SELECT * FROM rewards WHERE id = ?1 AND circle_id = ?2 AND is_active = 1",
        &[json!(reward_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Reward not found"))?;
    let target_user = i64_field(&body, "userId").unwrap_or(user.id);
    if target_user != user.id {
        if !user.is_admin_or_manager() {
            return Err(ApiError::forbidden("Only admins or managers can request a reward for another member"));
        }
        let member = first(
            &db,
            "SELECT 1 AS x FROM user_circles WHERE user_id = ?1 AND circle_id = ?2 AND is_active = 1",
            &[json!(target_user), json!(user.circle_id)],
        )
        .await?;
        if member.is_none() {
            return Err(ApiError::bad_request("Selected user is not an active member of this circle"));
        }
    }
    let cost = db::i64_of(&reward, "points_cost");
    let member = first(
        &db,
        "SELECT points FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
        &[json!(target_user), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("Selected user is not an active member of this circle"))?;
    let points = db::i64_of(&member, "points");
    if points < cost {
        return Err(ApiError::bad_request("User does not have enough points"));
    }
    let auto_approve = db::bool_of(&reward, "auto_approve");
    let now = now_iso();
    let note = str_field(&body, "note");
    let inserted = execute(
        &db,
        "INSERT INTO reward_redemptions (reward_id, circle_id, user_id, reward_name, points_cost, status, note, requested_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        &[
            json!(reward_id),
            json!(user.circle_id),
            json!(target_user),
            json!(db::str_of(&reward, "name")),
            json!(cost),
            json!(if auto_approve { 1 } else { 0 }),
            json!(note),
            json!(now),
        ],
    )
    .await?;
    if auto_approve {
        // Deduct points immediately when auto-approved.
        execute(
            &db,
            "UPDATE user_circles SET points = points - ?1, points_redeemed = points_redeemed + ?2, updated_at = ?3 WHERE user_id = ?4 AND circle_id = ?5",
            &[json!(cost), json!(cost), json!(now), json!(target_user), json!(user.circle_id)],
        )
        .await?;
        execute(
            &db,
            "UPDATE reward_redemptions SET resolved_at = ?1, resolved_by = ?2 WHERE id = ?3",
            &[json!(now), json!(user.id), json!(inserted.last_row_id)],
        )
        .await?;
    }
    let row = first(&db, "SELECT * FROM reward_redemptions WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    res_json(row.as_ref().map(redemption_json).unwrap_or(Value::Null))
}

pub async fn get_redemptions(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "rewards:read").await?;
    let rows = if user.is_admin_or_manager() {
        query(
            &db,
            "SELECT * FROM reward_redemptions WHERE circle_id = ?1 ORDER BY id DESC",
            &[json!(user.circle_id)],
        )
        .await?
    } else {
        query(
            &db,
            "SELECT * FROM reward_redemptions WHERE circle_id = ?1 AND user_id = ?2 ORDER BY id DESC",
            &[json!(user.circle_id), json!(user.id)],
        )
        .await?
    };
    ok_json(Value::Array(rows.iter().map(redemption_json).collect()))
}

async fn resolve_redemption(
    req: &Request,
    env: &Env,
    id: &str,
    approve: bool,
) -> ApiResult<Response> {
    let (user, db) = auth_user(req, env, "rewards:approve").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("Only admins or managers can resolve redemptions"));
    }
    let redemption_id = parse_id(id)?;
    let redemption = first(
        &db,
        "SELECT * FROM reward_redemptions WHERE id = ?1 AND circle_id = ?2",
        &[json!(redemption_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Redemption not found"))?;
    if db::i64_of(&redemption, "status") != 0 {
        return Err(ApiError::bad_request("Redemption already resolved"));
    }
    let now = now_iso();
    let target_user = db::i64_of(&redemption, "user_id");
    let cost = db::i64_of(&redemption, "points_cost");
    if approve {
        let member = first(
            &db,
            "SELECT points FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
            &[json!(target_user), json!(user.circle_id)],
        )
        .await?;
        if member.as_ref().map(|m| db::i64_of(m, "points")).unwrap_or(0) < cost {
            return Err(ApiError::bad_request("User does not have enough points"));
        }
        execute(
            &db,
            "UPDATE user_circles SET points = points - ?1, points_redeemed = points_redeemed + ?2, updated_at = ?3 WHERE user_id = ?4 AND circle_id = ?5",
            &[json!(cost), json!(cost), json!(now), json!(target_user), json!(user.circle_id)],
        )
        .await?;
        execute(
            &db,
            "INSERT INTO points_histories (action, points, created_at, created_by, user_id, circle_id) VALUES (2, ?1, ?2, ?3, ?4, ?5)",
            &[json!(cost), json!(now), json!(user.id), json!(target_user), json!(user.circle_id)],
        )
        .await?;
    }
    execute(
        &db,
        "UPDATE reward_redemptions SET status = ?1, resolved_at = ?2, resolved_by = ?3 WHERE id = ?4",
        &[json!(if approve { 1 } else { 2 }), json!(now), json!(user.id), json!(redemption_id)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM reward_redemptions WHERE id = ?1", &[json!(redemption_id)]).await?;
    res_json(row.as_ref().map(redemption_json).unwrap_or(Value::Null))
}

pub async fn approve_redemption(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    resolve_redemption(&req, &env, id, true).await
}

pub async fn reject_redemption(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    resolve_redemption(&req, &env, id, false).await
}

pub async fn _unused() {
    let _ = circles::add_points;
}
