use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{auth_user, body_json, i64_field, ok_json, parse_id, query_param, res_json, str_field};
use serde_json::{json, Value};
use worker::*;

async fn thing_json(db: &D1Database, row: &Value) -> ApiResult<Value> {
    let id = db::i64_of(row, "id");
    let links = query(db, "SELECT * FROM thing_chores WHERE thing_id = ?1", &[json!(id)]).await?;
    let thing_chores: Vec<Value> = links
        .iter()
        .map(|l| {
            json!({
                "thingId": db::i64_of(l, "thing_id"),
                "choreId": db::i64_of(l, "chore_id"),
                "triggerState": db::str_of(l, "trigger_state"),
                "condition": db::str_of(l, "condition"),
            })
        })
        .collect();
    Ok(json!({
        "id": id,
        "userID": db::i64_of(row, "user_id"),
        "circleId": db::i64_of(row, "circle_id"),
        "name": db::str_of(row, "name"),
        "state": db::str_of(row, "state"),
        "type": db::str_of(row, "type"),
        "thingChores": thing_chores,
        "updatedAt": row.get("updated_at").cloned().unwrap_or(Value::Null),
        "createdAt": row.get("created_at").cloned().unwrap_or(Value::Null),
    }))
}

fn state_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

async fn save_thing_chores(db: &D1Database, thing_id: i64, links: &[Value]) -> ApiResult<()> {
    execute(db, "DELETE FROM thing_chores WHERE thing_id = ?1", &[json!(thing_id)]).await?;
    for l in links {
        let chore_id = l.get("choreId").and_then(|v| v.as_i64()).unwrap_or(0);
        if chore_id == 0 {
            continue;
        }
        let trigger_state = l.get("triggerState").map(state_text).unwrap_or_default();
        let condition = l.get("condition").and_then(|v| v.as_str()).unwrap_or("").to_string();
        execute(
            db,
            "INSERT OR REPLACE INTO thing_chores (thing_id, chore_id, trigger_state, condition) VALUES (?1, ?2, ?3, ?4)",
            &[json!(thing_id), json!(chore_id), json!(trigger_state), json!(condition)],
        )
        .await?;
    }
    Ok(())
}

/// Evaluate whether a thing's new state satisfies a linked chore trigger and
/// complete the chore when it does.
async fn apply_triggers(db: &D1Database, thing: &Value, new_state: &str, user_id: i64, circle_id: i64) -> ApiResult<()> {
    let thing_id = db::i64_of(thing, "id");
    let links = query(db, "SELECT * FROM thing_chores WHERE thing_id = ?1", &[json!(thing_id)]).await?;
    for l in links {
        let trigger_state = db::str_of(&l, "trigger_state");
        let condition = db::str_of(&l, "condition");
        let matched = if condition.is_empty() {
            trigger_state == new_state
        } else {
            match condition {
                "eq" | "equals" | "==" => trigger_state == new_state,
                "ne" | "not_equals" | "!=" => trigger_state != new_state,
                _ => trigger_state == new_state,
            }
        };
        if !matched {
            continue;
        }
        let chore_id = db::i64_of(&l, "chore_id");
        if let Some(chore) = first(
            db,
            "SELECT * FROM chores WHERE id = ?1 AND circle_id = ?2 AND is_active = 1",
            &[json!(chore_id), json!(circle_id)],
        )
        .await?
        {
            let now = now_iso();
            let sync_version = db::i64_of(&chore, "sync_version") + 1;
            execute(
                db,
                "INSERT INTO chore_histories (chore_id, performed_at, completed_by, assigned_to, due_date, updated_at, created_at, status, points, sync_version) VALUES (?1, ?2, ?3, ?4, ?5, ?2, ?2, 1, ?6, ?7)",
                &[
                    json!(chore_id),
                    json!(now),
                    json!(user_id),
                    json!(chore.get("assigned_to").cloned().unwrap_or(Value::Null)),
                    json!(chore.get("next_due_date").cloned().unwrap_or(Value::Null)),
                    json!(chore.get("points").cloned().unwrap_or(Value::Null)),
                    json!(sync_version),
                ],
            )
            .await?;
            execute(
                db,
                "UPDATE chores SET is_active = 0, updated_at = ?1, updated_by = ?2, sync_version = ?3 WHERE id = ?4",
                &[json!(now), json!(user_id), json!(sync_version), json!(chore_id)],
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn get_things(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:read").await?;
    let rows = query(&db, "SELECT * FROM things WHERE circle_id = ?1 ORDER BY id", &[json!(user.circle_id)]).await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(thing_json(&db, r).await?);
    }
    res_json(Value::Array(out))
}

pub async fn create_thing(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:write").await?;
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let kind = str_field(&body, "type").unwrap_or_else(|| "text".into());
    if !matches!(kind.as_str(), "text" | "number" | "boolean" | "action") {
        return Err(ApiError::bad_request("Invalid thing type"));
    }
    let state = body.get("state").map(state_text).unwrap_or_default();
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO things (user_id, circle_id, name, state, type, updated_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        &[json!(user.id), json!(user.circle_id), json!(name), json!(state), json!(kind), json!(now)],
    )
    .await?;
    let thing_id = inserted.last_row_id;
    if let Some(arr) = body.get("thingChores").and_then(|v| v.as_array()) {
        save_thing_chores(&db, thing_id, arr).await?;
    }
    execute(
        &db,
        "INSERT INTO thing_histories (thing_id, state, updated_at, created_at) VALUES (?1, ?2, ?3, ?3)",
        &[json!(thing_id), json!(state), json!(now)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM things WHERE id = ?1", &[json!(thing_id)]).await?;
    let value = match row {
        Some(r) => thing_json(&db, &r).await?,
        None => Value::Null,
    };
    res_json(value)
}

pub async fn update_thing(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:write").await?;
    let body = body_json(&mut req).await?;
    let thing_id = i64_field(&body, "id").ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    let row = first(
        &db,
        "SELECT * FROM things WHERE id = ?1 AND circle_id = ?2",
        &[json!(thing_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Thing not found"))?;
    let name = str_field(&body, "name");
    let kind = str_field(&body, "type");
    let now = now_iso();
    execute(
        &db,
        "UPDATE things SET name = COALESCE(?1, name), type = COALESCE(?2, type), updated_at = ?3 WHERE id = ?4",
        &[json!(name), json!(kind), json!(now), json!(thing_id)],
    )
    .await?;
    if let Some(arr) = body.get("thingChores").and_then(|v| v.as_array()) {
        save_thing_chores(&db, thing_id, arr).await?;
    }
    let updated = first(&db, "SELECT * FROM things WHERE id = ?1", &[json!(thing_id)]).await?.unwrap_or(row);
    res_json(thing_json(&db, &updated).await?)
}

pub async fn update_thing_state(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:write").await?;
    let thing_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let new_state = state_text(body.get("state").unwrap_or(&Value::Null));
    let thing = first(
        &db,
        "SELECT * FROM things WHERE id = ?1 AND circle_id = ?2",
        &[json!(thing_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Thing not found"))?;
    let now = now_iso();
    execute(
        &db,
        "UPDATE things SET state = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(new_state), json!(now), json!(thing_id)],
    )
    .await?;
    execute(
        &db,
        "INSERT INTO thing_histories (thing_id, state, updated_at, created_at) VALUES (?1, ?2, ?3, ?3)",
        &[json!(thing_id), json!(new_state), json!(now)],
    )
    .await?;
    apply_triggers(&db, &thing, &new_state, user.id, user.circle_id).await?;
    let updated = first(&db, "SELECT * FROM things WHERE id = ?1", &[json!(thing_id)]).await?.unwrap_or(thing);
    res_json(thing_json(&db, &updated).await?)
}

pub async fn get_thing_history(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:read").await?;
    let thing_id = parse_id(id)?;
    if first(&db, "SELECT id FROM things WHERE id = ?1 AND circle_id = ?2", &[json!(thing_id), json!(user.circle_id)]).await?.is_none() {
        return Err(ApiError::not_found("Thing not found"));
    }
    let rows = query(
        &db,
        "SELECT * FROM thing_histories WHERE thing_id = ?1 ORDER BY id DESC LIMIT 200",
        &[json!(thing_id)],
    )
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|h| {
            json!({
                "id": db::i64_of(h, "id"),
                "thingId": db::i64_of(h, "thing_id"),
                "state": db::str_of(h, "state"),
                "updatedAt": h.get("updated_at").cloned().unwrap_or(Value::Null),
                "createdAt": h.get("created_at").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    res_json(Value::Array(out))
}

pub async fn delete_thing(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:write").await?;
    let thing_id = parse_id(id)?;
    let res = execute(
        &db,
        "DELETE FROM things WHERE id = ?1 AND circle_id = ?2",
        &[json!(thing_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Thing not found"));
    }
    execute(&db, "DELETE FROM thing_chores WHERE thing_id = ?1", &[json!(thing_id)]).await?;
    execute(&db, "DELETE FROM thing_histories WHERE thing_id = ?1", &[json!(thing_id)]).await?;
    ok_json(json!({ "message": "Thing deleted successfully" }))
}

// ── External API (eapi) variants ────────────────────────────────────────────

pub async fn eapi_get_things(req: Request, env: Env) -> ApiResult<Response> {
    get_things(req, env).await
}

pub async fn eapi_get_thing(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:read").await?;
    let thing_id = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM things WHERE id = ?1 AND circle_id = ?2",
        &[json!(thing_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Thing not found"))?;
    res_json(thing_json(&db, &row).await?)
}

/// GET /eapi/v1/things/:id/state?state=X — updates state and returns the thing.
pub async fn eapi_change_state(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "things:write").await?;
    let thing_id = parse_id(id)?;
    let new_state = query_param(&req, "state")
        .or_else(|| query_param(&req, "value"))
        .ok_or_else(|| ApiError::bad_request("Invalid request: state is required"))?;
    let thing = first(
        &db,
        "SELECT * FROM things WHERE id = ?1 AND circle_id = ?2",
        &[json!(thing_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Thing not found"))?;
    let now = now_iso();
    execute(
        &db,
        "UPDATE things SET state = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(new_state), json!(now), json!(thing_id)],
    )
    .await?;
    execute(
        &db,
        "INSERT INTO thing_histories (thing_id, state, updated_at, created_at) VALUES (?1, ?2, ?3, ?3)",
        &[json!(thing_id), json!(new_state), json!(now)],
    )
    .await?;
    apply_triggers(&db, &thing, &new_state, user.id, user.circle_id).await?;
    let updated = first(&db, "SELECT * FROM things WHERE id = ?1", &[json!(thing_id)]).await?.unwrap_or(thing);
    res_json(thing_json(&db, &updated).await?)
}
