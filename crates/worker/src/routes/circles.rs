use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{
    auth_user, body_json, i64_field, ok_json, parse_id, query_param, res_json, str_field,
};
use serde_json::{json, Value};
use worker::*;

fn member_json(row: &Value) -> Value {
    json!({
        "id": db::i64_of(row, "id"),
        "userId": db::i64_of(row, "user_id"),
        "circleId": db::i64_of(row, "circle_id"),
        "role": db::str_of(row, "role"),
        "isActive": db::bool_of(row, "is_active"),
        "createdAt": db::str_of(row, "created_at"),
        "updatedAt": db::str_of(row, "updated_at"),
        "points": db::i64_of(row, "points"),
        "pointsRedeemed": db::i64_of(row, "points_redeemed"),
        "username": db::str_of(row, "username"),
        "displayName": db::str_of(row, "display_name"),
        "image": db::str_of(row, "image"),
    })
}

pub async fn get_members(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let rows = query(
        &db,
        "SELECT uc.*, u.username AS username, u.display_name AS display_name, u.image AS image FROM user_circles uc JOIN users u ON u.id = uc.user_id WHERE uc.circle_id = ?1 AND uc.is_active = 1 ORDER BY uc.id",
        &[json!(user.circle_id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(member_json).collect()))
}

pub async fn get_circles(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let rows = query(
        &db,
        "SELECT c.*, uc.role AS role, uc.is_active AS is_active FROM circles c JOIN user_circles uc ON uc.circle_id = c.id WHERE uc.user_id = ?1 AND uc.is_active = 1 ORDER BY c.id",
        &[json!(user.id)],
    )
    .await?;
    let mut out: Vec<Value> = Vec::new();
    for r in rows {
        if let Some(bound) = user_bound_circle(&user) {
            if db::i64_of(&r, "id") != bound {
                continue;
            }
        }
        out.push(json!({
            "id": db::i64_of(&r, "id"),
            "name": db::str_of(&r, "name"),
            "created_by": db::i64_of(&r, "created_by"),
            "created_at": db::str_of(&r, "created_at"),
            "updated_at": db::str_of(&r, "updated_at"),
            "invite_code": db::str_of(&r, "invite_code"),
            "disabled": db::bool_of(&r, "disabled"),
            "webhook_url": r.get("webhook_url").cloned().unwrap_or(Value::Null),
            "userRole": db::str_of(&r, "role"),
        }));
    }
    res_json(Value::Array(out))
}

fn user_bound_circle(user: &crate::auth::CurrentUser) -> Option<i64> {
    if user.is_api_token() {
        Some(user.circle_id)
    } else {
        None
    }
}

pub async fn join_circle(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let invite_code = query_param(&req, "invite_code")
        .or_else(|| str_field(&body_placeholder(), "invite_code"))
        .unwrap_or_default();
    let invite_code = if invite_code.is_empty() {
        let body = body_json(&mut req).await.unwrap_or(Value::Null);
        str_field(&body, "invite_code").or_else(|| str_field(&body, "inviteCode")).unwrap_or_default()
    } else {
        invite_code
    };
    if invite_code.is_empty() {
        return Err(ApiError::bad_request("Invalid request"));
    }
    let circle = first(&db, "SELECT * FROM circles WHERE invite_code = ?1", &[json!(invite_code)])
        .await?
        .ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let circle_id = db::i64_of(&circle, "id");
    if circle_id == user.circle_id {
        return Err(ApiError::conflict("You are already a member of this circle"));
    }
    let existing = first(
        &db,
        "SELECT id FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
        &[json!(user.id), json!(circle_id)],
    )
    .await?;
    if existing.is_none() {
        execute(
            &db,
            "INSERT INTO user_circles (user_id, circle_id, role, is_active, created_at, updated_at) VALUES (?1, ?2, 'member', 0, ?3, ?4)",
            &[json!(user.id), json!(circle_id), json!(now_iso()), json!(now_iso())],
        )
        .await?;
    }
    res_json(json!("User Requested to join circle successfully"))
}

fn body_placeholder() -> Value {
    Value::Null
}

pub async fn leave_circle(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let members = query(
        &db,
        "SELECT user_id, role FROM user_circles WHERE circle_id = ?1 AND is_active = 1",
        &[json!(user.circle_id)],
    )
    .await?;
    let admins = members.iter().filter(|m| db::str_of(m, "role") == "admin").count();
    let is_admin = members
        .iter()
        .any(|m| db::i64_of(m, "user_id") == user.id && db::str_of(m, "role") == "admin");
    if is_admin && admins <= 1 && members.len() > 1 {
        return Err(ApiError::bad_request(
            "As the only admin, you need to transfer admin rights before leaving",
        ));
    }
    let other = first(
        &db,
        "SELECT circle_id FROM user_circles WHERE user_id = ?1 AND circle_id != ?2 ORDER BY id LIMIT 1",
        &[json!(user.id), json!(user.circle_id)],
    )
    .await?;
    if let Some(other_circle) = other {
        let new_circle = db::i64_of(&other_circle, "circle_id");
        execute(
            &db,
            "DELETE FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
            &[json!(user.id), json!(user.circle_id)],
        )
        .await?;
        execute(
            &db,
            "UPDATE user_circles SET is_active = 1, updated_at = ?1 WHERE user_id = ?2 AND circle_id = ?3",
            &[json!(now_iso()), json!(user.id), json!(new_circle)],
        )
        .await?;
        execute(
            &db,
            "UPDATE users SET circle_id = ?1 WHERE id = ?2",
            &[json!(new_circle), json!(user.id)],
        )
        .await?;
        execute(
            &db,
            "UPDATE chores SET assigned_to = NULL WHERE assigned_to = ?1 AND circle_id = ?2",
            &[json!(user.id), json!(user.circle_id)],
        )
        .await?;
        res_json(json!("Left circle successfully"))
    } else {
        Err(ApiError::bad_request("You cannot leave the circle without another circle to join"))
    }
}

pub async fn pending_members(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You are not an admin of this circle"));
    }
    let rows = query(
        &db,
        "SELECT uc.*, u.username AS username, u.display_name AS display_name, u.image AS image FROM user_circles uc JOIN users u ON u.id = uc.user_id WHERE uc.circle_id = ?1 AND uc.is_active = 0 ORDER BY uc.id",
        &[json!(user.circle_id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(member_json).collect()))
}

pub async fn accept_request(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You are not an admin of this circle"));
    }
    let request_id = query_param(&req, "requestId")
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let pending = first(
        &db,
        "SELECT * FROM user_circles WHERE id = ?1 AND circle_id = ?2 AND is_active = 0",
        &[json!(request_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let pending_user = db::i64_of(&pending, "user_id");
    execute(
        &db,
        "UPDATE user_circles SET is_active = 1, updated_at = ?1 WHERE id = ?2",
        &[json!(now_iso()), json!(request_id)],
    )
    .await?;
    execute(
        &db,
        "DELETE FROM user_circles WHERE user_id = ?1 AND circle_id != ?2 AND is_active = 1",
        &[json!(pending_user), json!(user.circle_id)],
    )
    .await?;
    execute(
        &db,
        "UPDATE users SET circle_id = ?1 WHERE id = ?2",
        &[json!(user.circle_id), json!(pending_user)],
    )
    .await?;
    res_json(json!("Join request accepted"))
}

pub async fn decline_request(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You are not an admin of this circle"));
    }
    let request_id = query_param(&req, "requestId")
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let res = execute(
        &db,
        "DELETE FROM user_circles WHERE id = ?1 AND circle_id = ?2 AND is_active = 0",
        &[json!(request_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::bad_request("Invalid request"));
    }
    res_json(json!("Join request declined"))
}

pub async fn change_role(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You are not an admin of this circle"));
    }
    let body = body_json(&mut req).await?;
    let member_id = i64_field(&body, "memberId").or_else(|| i64_field(&body, "userId")).unwrap_or(0);
    let role = str_field(&body, "role").unwrap_or_default();
    if !matches!(role.as_str(), "admin" | "member" | "manager") {
        return Err(ApiError::bad_request("Invalid role"));
    }
    let res = execute(
        &db,
        "UPDATE user_circles SET role = ?1, updated_at = ?2 WHERE user_id = ?3 AND circle_id = ?4 AND is_active = 1",
        &[json!(role), json!(now_iso()), json!(member_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::bad_request("User is not a member of this circle"));
    }
    res_json(json!("Member role changed successfully"))
}

pub async fn delete_member(req: Request, env: Env, circle_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "circle:read").await?;
    let cid = parse_id(circle_id)?;
    if cid != user.circle_id {
        return Err(ApiError::bad_request("You are not a member of this circle"));
    }
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You are not an admin of this circle"));
    }
    let member_id = query_param(&req, "member_id")
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    if member_id == user.id {
        return Err(ApiError::bad_request("You cannot remove yourself from the circle"));
    }
    execute(
        &db,
        "UPDATE user_circles SET is_active = 0, updated_at = ?1 WHERE user_id = ?2 AND circle_id = ?3",
        &[json!(now_iso()), json!(member_id), json!(cid)],
    )
    .await?;
    res_json(json!("Member deleted successfully"))
}

pub async fn redeem_points(mut req: Request, env: Env, circle_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let cid = parse_id(circle_id)?;
    if cid != user.circle_id {
        return Err(ApiError::bad_request("You are not a member of this circle"));
    }
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You are not an admin of this circle"));
    }
    let body = body_json(&mut req).await?;
    let points = i64_field(&body, "points").unwrap_or(0);
    let target = i64_field(&body, "userId").unwrap_or(0);
    if points <= 0 {
        return Err(ApiError::bad_request("Invalid request"));
    }
    let member = first(
        &db,
        "SELECT * FROM user_circles WHERE user_id = ?1 AND circle_id = ?2 AND is_active = 1",
        &[json!(target), json!(cid)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("User is not a member of this circle"))?;
    if db::i64_of(&member, "points") - points < 0 {
        return Err(ApiError::bad_request("User does not have enough points"));
    }
    execute(
        &db,
        "UPDATE user_circles SET points = points - ?1, points_redeemed = points_redeemed + ?2, updated_at = ?3 WHERE user_id = ?4 AND circle_id = ?5",
        &[json!(points), json!(points), json!(now_iso()), json!(target), json!(cid)],
    )
    .await?;
    execute(
        &db,
        "INSERT INTO points_histories (action, points, created_at, created_by, user_id, circle_id) VALUES (2, ?1, ?2, ?3, ?4, ?5)",
        &[json!(points), json!(now_iso()), json!(user.id), json!(target), json!(cid)],
    )
    .await?;
    res_json(json!("Points redeemed successfully"))
}

/// Shared points award helper (used by chore completion & approval).
pub async fn add_points(
    db: &D1Database,
    user_id: i64,
    circle_id: i64,
    points: i64,
    created_by: i64,
) -> ApiResult<()> {
    if points == 0 {
        return Ok(());
    }
    let action = if points >= 0 { 0 } else { 1 };
    execute(
        db,
        "UPDATE user_circles SET points = points + ?1, updated_at = ?2 WHERE user_id = ?3 AND circle_id = ?4",
        &[json!(points), json!(now_iso()), json!(user_id), json!(circle_id)],
    )
    .await?;
    execute(
        db,
        "INSERT INTO points_histories (action, points, created_at, created_by, user_id, circle_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        &[json!(action), json!(points), json!(now_iso()), json!(created_by), json!(user_id), json!(circle_id)],
    )
    .await?;
    Ok(())
}
