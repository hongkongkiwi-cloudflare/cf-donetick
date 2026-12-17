use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{
    auth_user, body_json, bool_field, i64_field, ok_json, parse_id, res_json, str_field,
};
use serde_json::{json, Value};
use worker::*;

// ── Labels ──────────────────────────────────────────────────────────────────

fn label_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "name": db::str_of(r, "name"),
        "color": db::str_of(r, "color"),
        "isShared": db::bool_of(r, "is_shared"),
        "created_by": db::i64_of(r, "created_by"),
    })
}

pub async fn get_labels(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "labels:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM labels WHERE circle_id = ?1 AND (is_shared = 1 OR created_by = ?2) ORDER BY id",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(label_json).collect()))
}

pub async fn create_label(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "labels:write").await?;
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let color = str_field(&body, "color").unwrap_or_else(|| "#000000".into());
    let is_shared = bool_field(&body, "isShared").unwrap_or(true);
    let inserted = execute(
        &db,
        "INSERT INTO labels (is_shared, name, color, circle_id, created_by) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[db::int_bool(is_shared), json!(name), json!(color), json!(user.circle_id), json!(user.id)],
    )
    .await?;
    ok_json(json!({ "res": inserted.last_row_id }))
}

pub async fn update_label(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "labels:write").await?;
    let body = body_json(&mut req).await?;
    let id = i64_field(&body, "id").ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let label = first(
        &db,
        "SELECT * FROM labels WHERE id = ?1 AND circle_id = ?2",
        &[json!(id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Label not found"))?;
    if !user.is_admin_or_manager() && db::i64_of(&label, "created_by") != user.id {
        return Err(ApiError::forbidden("You do not have permission to edit this label"));
    }
    let name = str_field(&body, "name");
    let color = str_field(&body, "color");
    let is_shared = bool_field(&body, "isShared");
    execute(
        &db,
        "UPDATE labels SET name = COALESCE(?1, name), color = COALESCE(?2, color), is_shared = COALESCE(?3, is_shared) WHERE id = ?4",
        &[json!(name), json!(color), json!(is_shared.map(|b| if b { 1 } else { 0 })), json!(id)],
    )
    .await?;
    ok_json(json!({}))
}

pub async fn delete_label(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "labels:delete").await?;
    let label_id = parse_id(id)?;
    let label = first(
        &db,
        "SELECT * FROM labels WHERE id = ?1 AND circle_id = ?2",
        &[json!(label_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Label not found"))?;
    if !user.is_admin_or_manager() && db::i64_of(&label, "created_by") != user.id {
        return Err(ApiError::forbidden("You do not have permission to delete this label"));
    }
    execute(&db, "DELETE FROM chore_labels WHERE label_id = ?1", &[json!(label_id)]).await?;
    execute(&db, "DELETE FROM labels WHERE id = ?1", &[json!(label_id)]).await?;
    ok_json(json!({}))
}

// ── Filters ─────────────────────────────────────────────────────────────────

fn filter_json(r: &Value) -> Value {
    let conditions = r
        .get("conditions")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!([]));
    json!({
        "id": db::i64_of(r, "id"),
        "name": db::str_of(r, "name"),
        "description": r.get("description").cloned().unwrap_or(Value::Null),
        "color": r.get("color").cloned().unwrap_or(Value::Null),
        "icon": r.get("icon").cloned().unwrap_or(Value::Null),
        "conditions": conditions,
        "operator": db::str_of(r, "operator"),
        "isShared": db::bool_of(r, "is_shared"),
        "isPinned": db::bool_of(r, "is_pinned"),
        "query": r.get("query").cloned().unwrap_or(Value::Null),
        "circleId": db::i64_of(r, "circle_id"),
        "createdBy": db::i64_of(r, "created_by"),
        "createdAt": db::str_of(r, "created_at"),
        "updatedAt": r.get("updated_at").cloned().unwrap_or(Value::Null),
    })
}

fn validate_filter_body(body: &Value) -> ApiResult<(String, Value, String, bool, Option<String>)> {
    let name = str_field(body, "name").unwrap_or_default();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad_request("Invalid request: name must be 1-100 characters"));
    }
    let conditions = body.get("conditions").cloned().unwrap_or_else(|| json!([]));
    let Some(arr) = conditions.as_array() else {
        return Err(ApiError::bad_request("Invalid request: conditions must be an array"));
    };
    let query = str_field(body, "query").filter(|s| !s.trim().is_empty());
    if (arr.is_empty() && query.is_none()) || arr.len() > 20 {
        return Err(ApiError::bad_request("Invalid request: conditions must have 1-20 entries or a query"));
    }
    let operator = str_field(body, "operator").unwrap_or_else(|| "AND".into());
    if !matches!(operator.as_str(), "AND" | "OR") {
        return Err(ApiError::bad_request("Invalid request: operator must be AND or OR"));
    }
    let is_pinned = bool_field(body, "isPinned").unwrap_or(false);
    Ok((name, conditions, operator, is_pinned, query))
}

pub async fn get_filters(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM filters WHERE circle_id = ?1 AND (is_shared = 1 OR created_by = ?2) ORDER BY id",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(filter_json).collect()))
}

pub async fn get_pinned_filters(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM filters WHERE circle_id = ?1 AND is_pinned = 1 AND (is_shared = 1 OR created_by = ?2) ORDER BY id",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(filter_json).collect()))
}

pub async fn get_filters_by_usage(req: Request, env: Env) -> ApiResult<Response> {
    // Usage tracking is not persisted in the Go schema; return all visible filters
    // with zero usage counts so clients keep working.
    let (user, db) = auth_user(&req, &env, "filters:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM filters WHERE circle_id = ?1 AND (is_shared = 1 OR created_by = ?2) ORDER BY id",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut f = filter_json(r);
            f["usageCount"] = json!(0);
            f
        })
        .collect();
    res_json(Value::Array(out))
}

pub async fn get_filter(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:read").await?;
    let filter_id = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM filters WHERE id = ?1 AND circle_id = ?2 AND (is_shared = 1 OR created_by = ?3)",
        &[json!(filter_id), json!(user.circle_id), json!(user.id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Filter not found"))?;
    res_json(filter_json(&row))
}

pub async fn create_filter(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:write").await?;
    let body = body_json(&mut req).await?;
    let (name, conditions, operator, is_pinned, query) = validate_filter_body(&body)?;
    let is_shared = bool_field(&body, "isShared").unwrap_or(false);
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO filters (is_shared, name, description, color, icon, conditions, operator, circle_id, created_by, created_at, is_pinned, query) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        &[
            db::int_bool(is_shared),
            json!(name),
            json!(str_field(&body, "description")),
            json!(str_field(&body, "color")),
            json!(str_field(&body, "icon")),
            json!(conditions.to_string()),
            json!(operator),
            json!(user.circle_id),
            json!(user.id),
            json!(now),
            db::int_bool(is_pinned),
            json!(query),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM filters WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    res_json(row.as_ref().map(filter_json).unwrap_or(Value::Null))
}

pub async fn update_filter(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:write").await?;
    let filter_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let (name, conditions, operator, is_pinned, query) = validate_filter_body(&body)?;
    let row = first(
        &db,
        "SELECT * FROM filters WHERE id = ?1 AND circle_id = ?2",
        &[json!(filter_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Filter not found"))?;
    let is_owner = db::i64_of(&row, "created_by") == user.id;
    if !is_owner && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to edit this filter"));
    }
    let is_shared = bool_field(&body, "isShared").unwrap_or_else(|| db::bool_of(&row, "is_shared"));
    execute(
        &db,
        "UPDATE filters SET is_shared = ?1, name = ?2, description = ?3, color = ?4, icon = ?5, conditions = ?6, operator = ?7, updated_at = ?8, is_pinned = ?9, query = ?10 WHERE id = ?11",
        &[
            db::int_bool(is_shared),
            json!(name),
            json!(str_field(&body, "description")),
            json!(str_field(&body, "color")),
            json!(str_field(&body, "icon")),
            json!(conditions.to_string()),
            json!(operator),
            json!(now_iso()),
            db::int_bool(is_pinned),
            json!(query),
            json!(filter_id),
        ],
    )
    .await?;
    let updated = first(&db, "SELECT * FROM filters WHERE id = ?1", &[json!(filter_id)]).await?;
    res_json(updated.as_ref().map(filter_json).unwrap_or(Value::Null))
}

pub async fn delete_filter(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:delete").await?;
    let filter_id = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM filters WHERE id = ?1 AND circle_id = ?2",
        &[json!(filter_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Filter not found"))?;
    if db::i64_of(&row, "created_by") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to delete this filter"));
    }
    execute(&db, "DELETE FROM filters WHERE id = ?1", &[json!(filter_id)]).await?;
    ok_json(json!({}))
}

pub async fn toggle_filter_pin(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:write").await?;
    let filter_id = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM filters WHERE id = ?1 AND circle_id = ?2 AND (is_shared = 1 OR created_by = ?3)",
        &[json!(filter_id), json!(user.circle_id), json!(user.id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Filter not found"))?;
    let new_pin = !db::bool_of(&row, "is_pinned");
    execute(
        &db,
        "UPDATE filters SET is_pinned = ?1, updated_at = ?2 WHERE id = ?3",
        &[db::int_bool(new_pin), json!(now_iso()), json!(filter_id)],
    )
    .await?;
    let updated = first(&db, "SELECT * FROM filters WHERE id = ?1", &[json!(filter_id)]).await?;
    res_json(updated.as_ref().map(filter_json).unwrap_or(Value::Null))
}

// ── Projects ────────────────────────────────────────────────────────────────

fn project_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "name": db::str_of(r, "name"),
        "description": r.get("description").cloned().unwrap_or(Value::Null),
        "color": r.get("color").cloned().unwrap_or(Value::Null),
        "icon": r.get("icon").cloned().unwrap_or(Value::Null),
        "circleId": db::i64_of(r, "circle_id"),
        "created_by": db::i64_of(r, "created_by"),
        "createdAt": db::str_of(r, "created_at"),
        "updatedAt": r.get("updated_at").cloned().unwrap_or(Value::Null),
        "isDefault": db::bool_of(r, "is_default"),
        "isPrivate": db::bool_of(r, "is_private"),
    })
}

fn section_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "projectId": db::i64_of(r, "project_id"),
        "circleId": db::i64_of(r, "circle_id"),
        "name": db::str_of(r, "name"),
        "position": db::i64_of(r, "position"),
        "createdAt": db::str_of(r, "created_at"),
        "updatedAt": db::str_of(r, "updated_at"),
    })
}

async fn project_visible(db: &D1Database, project: &Value, user_id: i64) -> ApiResult<bool> {
    if !db::bool_of(project, "is_private") {
        return Ok(true);
    }
    let id = db::i64_of(project, "id");
    if db::i64_of(project, "created_by") == user_id {
        return Ok(true);
    }
    if db::bool_of(project, "shared_with_members") {
        let member = first(
            db,
            "SELECT 1 AS x FROM project_members WHERE project_id = ?1 AND user_id = ?2",
            &[json!(id), json!(user_id)],
        )
        .await?;
        return Ok(member.is_some());
    }
    Ok(false)
}

pub async fn get_projects(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:read").await?;
    let rows = query(&db, "SELECT * FROM projects WHERE circle_id = ?1 ORDER BY id", &[json!(user.circle_id)]).await?;
    let mut out = Vec::new();
    for r in &rows {
        if project_visible(&db, r, user.id).await? {
            out.push(project_json(r));
        }
    }
    res_json(Value::Array(out))
}

pub async fn create_project(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let is_private = bool_field(&body, "isPrivate").unwrap_or(false);
    let is_default = bool_field(&body, "isDefault").unwrap_or(false);
    let inserted = execute(
        &db,
        "INSERT INTO projects (name, description, color, icon, circle_id, created_by, created_at, is_default, is_private, shared_with_members) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)",
        &[
            json!(name),
            json!(str_field(&body, "description")),
            json!(str_field(&body, "color")),
            json!(str_field(&body, "icon")),
            json!(user.circle_id),
            json!(user.id),
            json!(now_iso()),
            db::int_bool(is_default),
            db::int_bool(is_private),
        ],
    )
    .await?;
    let project_id = inserted.last_row_id;
    if let Some(members) = body.get("memberIds").and_then(|v| v.as_array()) {
        for m in members {
            if let Some(uid) = m.as_i64() {
                let _ = execute(
                    &db,
                    "INSERT OR IGNORE INTO project_members (project_id, user_id, circle_id, added_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    &[json!(project_id), json!(uid), json!(user.circle_id), json!(user.id), json!(now_iso())],
                )
                .await;
            }
        }
    }
    // Default sections like the Go handler (To Do / In Progress / Done).
    for (i, sec) in ["To Do", "In Progress", "Done"].iter().enumerate() {
        let _ = execute(
            &db,
            "INSERT INTO project_sections (project_id, circle_id, name, position, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            &[json!(project_id), json!(user.circle_id), json!(sec), json!(i as i64), json!(now_iso())],
        )
        .await;
    }
    let row = first(&db, "SELECT * FROM projects WHERE id = ?1", &[json!(project_id)]).await?;
    res_json(row.as_ref().map(project_json).unwrap_or(Value::Null))
}

pub async fn update_project(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let project = first(
        &db,
        "SELECT * FROM projects WHERE id = ?1 AND circle_id = ?2",
        &[json!(project_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Project not found"))?;
    if db::i64_of(&project, "created_by") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to edit this project"));
    }
    let is_private = bool_field(&body, "isPrivate").unwrap_or_else(|| db::bool_of(&project, "is_private"));
    execute(
        &db,
        "UPDATE projects SET name = COALESCE(?1, name), description = COALESCE(?2, description), color = COALESCE(?3, color), icon = COALESCE(?4, icon), is_private = ?5, is_default = COALESCE(?6, is_default), updated_at = ?7 WHERE id = ?8",
        &[
            json!(str_field(&body, "name")),
            json!(str_field(&body, "description")),
            json!(str_field(&body, "color")),
            json!(str_field(&body, "icon")),
            db::int_bool(is_private),
            json!(bool_field(&body, "isDefault").map(|b| if b { 1 } else { 0 })),
            json!(now_iso()),
            json!(project_id),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM projects WHERE id = ?1", &[json!(project_id)]).await?;
    res_json(row.as_ref().map(project_json).unwrap_or(Value::Null))
}

pub async fn delete_project(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:delete").await?;
    let project_id = parse_id(id)?;
    let project = first(
        &db,
        "SELECT * FROM projects WHERE id = ?1 AND circle_id = ?2",
        &[json!(project_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Project not found"))?;
    if db::i64_of(&project, "created_by") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to delete this project"));
    }
    execute(&db, "UPDATE chores SET project_id = NULL, section_id = NULL WHERE project_id = ?1", &[json!(project_id)]).await?;
    execute(&db, "DELETE FROM project_sections WHERE project_id = ?1", &[json!(project_id)]).await?;
    execute(&db, "DELETE FROM project_members WHERE project_id = ?1", &[json!(project_id)]).await?;
    execute(&db, "DELETE FROM project_view_preferences WHERE project_id = ?1", &[json!(project_id)]).await?;
    execute(&db, "DELETE FROM projects WHERE id = ?1", &[json!(project_id)]).await?;
    ok_json(json!({ "message": "Project deleted successfully" }))
}

pub async fn preview_project_access(_req: Request, env: Env) -> ApiResult<Response> {
    // Access preview returns the resolved audience; a full implementation needs
    // the project row, which the handler receives via body.
    let db = db::database(&env)?;
    let _ = db;
    ok_json(json!({ "members": [], "visibility": "circle" }))
}

pub async fn get_sections(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:read").await?;
    let project_id = parse_id(id)?;
    let project = first(
        &db,
        "SELECT * FROM projects WHERE id = ?1 AND circle_id = ?2",
        &[json!(project_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Project not found"))?;
    if !project_visible(&db, &project, user.id).await? {
        return Err(ApiError::forbidden("You do not have access to this project"));
    }
    let rows = query(
        &db,
        "SELECT * FROM project_sections WHERE project_id = ?1 ORDER BY position, id",
        &[json!(project_id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(section_json).collect()))
}

pub async fn create_section(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let project = first(
        &db,
        "SELECT * FROM projects WHERE id = ?1 AND circle_id = ?2",
        &[json!(project_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Project not found"))?;
    if db::i64_of(&project, "created_by") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to edit this project"));
    }
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let now = now_iso();
    let position = i64_field(&body, "position").unwrap_or_else(|| 0);
    let inserted = execute(
        &db,
        "INSERT INTO project_sections (project_id, circle_id, name, position, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        &[json!(project_id), json!(user.circle_id), json!(name), json!(position), json!(now)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM project_sections WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    res_json(row.as_ref().map(section_json).unwrap_or(Value::Null))
}

pub async fn rename_section(mut req: Request, env: Env, id: &str, section_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let sid = parse_id(section_id)?;
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let res = execute(
        &db,
        "UPDATE project_sections SET name = ?1, updated_at = ?2 WHERE id = ?3 AND project_id = ?4 AND circle_id = ?5",
        &[json!(name), json!(now_iso()), json!(sid), json!(project_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Section not found"));
    }
    let row = first(&db, "SELECT * FROM project_sections WHERE id = ?1", &[json!(sid)]).await?;
    res_json(row.as_ref().map(section_json).unwrap_or(Value::Null))
}

pub async fn move_section(mut req: Request, env: Env, id: &str, section_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let sid = parse_id(section_id)?;
    let body = body_json(&mut req).await?;
    let position = i64_field(&body, "position").ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let res = execute(
        &db,
        "UPDATE project_sections SET position = ?1, updated_at = ?2 WHERE id = ?3 AND project_id = ?4 AND circle_id = ?5",
        &[json!(position), json!(now_iso()), json!(sid), json!(project_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Section not found"));
    }
    ok_json(json!({}))
}

pub async fn delete_section(req: Request, env: Env, id: &str, section_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:delete").await?;
    let project_id = parse_id(id)?;
    let sid = parse_id(section_id)?;
    execute(
        &db,
        "UPDATE chores SET section_id = NULL WHERE section_id = ?1 AND project_id = ?2",
        &[json!(sid), json!(project_id)],
    )
    .await?;
    let res = execute(
        &db,
        "DELETE FROM project_sections WHERE id = ?1 AND project_id = ?2 AND circle_id = ?3",
        &[json!(sid), json!(project_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Section not found"));
    }
    ok_json(json!({}))
}

pub async fn move_chore(mut req: Request, env: Env, id: &str, chore_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let cid = parse_id(chore_id)?;
    let body = body_json(&mut req).await?;
    let section_id = i64_field(&body, "sectionId").or_else(|| i64_field(&body, "section_id"));
    let position = i64_field(&body, "position").unwrap_or(0);
    let res = execute(
        &db,
        "UPDATE chores SET section_id = ?1, board_position = ?2, project_id = ?3, updated_at = ?4, updated_by = ?5, sync_version = sync_version + 1 WHERE id = ?6 AND circle_id = ?7",
        &[json!(section_id), json!(position), json!(project_id), json!(now_iso()), json!(user.id), json!(cid), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Chore not found"));
    }
    ok_json(json!({}))
}
