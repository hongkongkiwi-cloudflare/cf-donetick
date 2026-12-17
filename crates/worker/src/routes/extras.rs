use crate::auth::CurrentUser;
use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{
    auth_user, body_json, bool_field, chores, i64_field, ok_json, parse_id, query_param,
    res_json, status_json, str_field,
};
use crate::todoist::{self, parse_tz};
use chrono::{DateTime, Datelike, Duration, Utc};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use worker::*;

// ── Shared helpers ──────────────────────────────────────────────────────────

async fn label_names_for(db: &D1Database, chore_id: i64) -> ApiResult<Vec<String>> {
    let rows = query(
        db,
        "SELECT l.name FROM labels l JOIN chore_labels cl ON cl.label_id = l.id WHERE cl.chore_id = ?1",
        &[json!(chore_id)],
    )
    .await?;
    Ok(rows
        .iter()
        .map(|r| db::str_of(r, "name").to_string())
        .collect())
}

async fn project_name_of(db: &D1Database, project_id: Option<i64>) -> ApiResult<Option<String>> {
    let Some(pid) = project_id else { return Ok(None) };
    let row = first(db, "SELECT name FROM projects WHERE id = ?1", &[json!(pid)]).await?;
    Ok(row.map(|r| db::str_of(&r, "name").to_string()))
}

async fn ensure_label(db: &D1Database, user: &CurrentUser, name: &str) -> ApiResult<i64> {
    if let Some(row) = first(
        db,
        "SELECT id FROM labels WHERE circle_id = ?1 AND name = ?2",
        &[json!(user.circle_id), json!(name)],
    )
    .await?
    {
        return Ok(db::i64_of(&row, "id"));
    }
    let inserted = execute(
        db,
        "INSERT INTO labels (is_shared, name, color, circle_id, created_by) VALUES (1, ?1, '#808080', ?2, ?3)",
        &[json!(name), json!(user.circle_id), json!(user.id)],
    )
    .await?;
    Ok(inserted.last_row_id)
}

async fn ensure_project(db: &D1Database, user: &CurrentUser, name: &str) -> ApiResult<i64> {
    if let Some(row) = first(
        db,
        "SELECT id FROM projects WHERE circle_id = ?1 AND name = ?2",
        &[json!(user.circle_id), json!(name)],
    )
    .await?
    {
        return Ok(db::i64_of(&row, "id"));
    }
    let now = now_iso();
    let inserted = execute(
        db,
        "INSERT INTO projects (name, circle_id, created_by, created_at, is_default, is_private, shared_with_members) VALUES (?1, ?2, ?3, ?4, 0, 0, 0)",
        &[json!(name), json!(user.circle_id), json!(user.id), json!(now)],
    )
    .await?;
    Ok(inserted.last_row_id)
}

fn membership_ok(user: &CurrentUser, row: &Value) -> bool {
    db::i64_of(row, "circle_id") == user.circle_id
}

// ── Quick Add ───────────────────────────────────────────────────────────────

/// POST /api/v1/chores/quick_add — parse natural-language text and create a chore.
pub async fn quick_add(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    let text = str_field(&body, "text").or_else(|| str_field(&body, "content")).unwrap_or_default();
    if text.trim().is_empty() {
        return Err(ApiError::bad_request("Invalid request: text is required"));
    }
    let tz = parse_tz(&user.timezone);
    let parsed = todoist::quick_add_parse(&text, tz);
    if parsed.name.trim().is_empty() {
        return Err(ApiError::bad_request("Invalid request: task name is required"));
    }

    let mut project_id = i64_field(&body, "projectId");
    if project_id.is_none() {
        if let Some(name) = &parsed.project {
            project_id = Some(ensure_project(&db, &user, name).await?);
        }
    }
    let mut labels_json = Vec::new();
    for name in &parsed.labels {
        let lid = ensure_label(&db, &user, name).await?;
        labels_json.push(json!({ "id": lid }));
    }
    // Explicit labels from the request are merged in.
    if let Some(arr) = body.get("labelsV2").and_then(|v| v.as_array()) {
        for l in arr {
            labels_json.push(l.clone());
        }
    }
    let priority = i64_field(&body, "priority").or(parsed.priority).unwrap_or(0);
    let due_str = parsed
        .due
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));

    let mut insert_body = json!({
        "name": parsed.name,
        "frequencyType": str_field(&body, "frequencyType")
            .or_else(|| parsed.frequency_type.clone())
            .unwrap_or_else(|| "once".into()),
        "frequency": i64_field(&body, "frequency").or(parsed.frequency).unwrap_or(1),
        "nextDueDate": due_str,
        "priority": priority,
        "projectId": project_id,
        "labelsV2": labels_json,
        "isInbox": body.get("isInbox").map(|_| bool_field(&body, "isInbox").unwrap_or(false)).unwrap_or(project_id.is_none()),
    });
    if let Some(unit) = &parsed.frequency_unit {
        insert_body["frequencyMetadata"] = json!({ "unit": unit });
    }
    if let Some(p) = project_id {
        insert_body["projectId"] = json!(p);
    }
    let chore_id = chores::insert_chore_from_body(&db, &user, &insert_body, true).await?;

    // Reminder relative to the due date (or now).
    if let Some(mins) = parsed.reminder_minutes {
        let remind_at = parsed
            .due
            .map(|d| d - Duration::minutes(mins))
            .unwrap_or_else(|| Utc::now() + Duration::minutes(mins));
        let at = remind_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let _ = execute(
            &db,
            "INSERT INTO chore_reminders (chore_id, circle_id, user_id, remind_at, relative_minutes, type, is_sent, created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'notification', 0, ?6)",
            &[json!(chore_id), json!(user.circle_id), json!(user.id), json!(at), json!(mins), json!(now_iso())],
        )
        .await;
    }
    emit_webhook(&db, &env, user.circle_id, "chore.created", json!({
        "choreId": chore_id,
        "name": parsed.name,
        "createdBy": user.id,
        "projectId": project_id,
    })).await;

    let row = chores::load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let chore = chores::chore_json(&db, &row, true).await?;
    ok_json(json!({
        "res": chore,
        "parsed": {
            "name": parsed.name,
            "due": due_str,
            "priority": parsed.priority,
            "labels": parsed.labels,
            "project": parsed.project,
            "reminderMinutes": parsed.reminder_minutes,
            "frequencyType": parsed.frequency_type,
            "frequency": parsed.frequency,
        }
    }))
}

// ── Views ───────────────────────────────────────────────────────────────────

async fn circle_chores(db: &D1Database, user: &CurrentUser, include_inactive: bool) -> ApiResult<Vec<Value>> {
    let sql = if include_inactive {
        "SELECT * FROM chores WHERE circle_id = ?1 ORDER BY board_position, sort_order, id"
    } else {
        "SELECT * FROM chores WHERE circle_id = ?1 AND is_active = 1 ORDER BY board_position, sort_order, id"
    };
    let rows = query(db, sql, &[json!(user.circle_id)]).await?;
    let mut out = Vec::new();
    for r in &rows {
        if chores::can_view_chore(db, r, user).await? {
            out.push(r.clone());
        }
    }
    Ok(out)
}

pub async fn view_inbox(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let rows = circle_chores(&db, &user, false).await?;
    let mut out = Vec::new();
    for r in &rows {
        let inbox = db::bool_of(r, "is_inbox") || db::opt_i64(r, "project_id").is_none();
        if inbox {
            out.push(chores::chore_json(&db, r, false).await?);
        }
    }
    res_json(Value::Array(out))
}

pub async fn view_today(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let tz = parse_tz(&user.timezone);
    let today = todoist::local_today(tz);
    let end = todoist::end_of_day_utc(today, tz);
    let rows = circle_chores(&db, &user, false).await?;
    let mut out = Vec::new();
    for r in &rows {
        let due = todoist::due_of(r);
        let include = match due {
            Some(d) => d < end,
            None => false,
        };
        if include {
            out.push(chores::chore_json(&db, r, false).await?);
        }
    }
    res_json(Value::Array(out))
}

pub async fn view_upcoming(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let tz = parse_tz(&user.timezone);
    let days: i64 = query_param(&req, "days").and_then(|s| s.parse().ok()).unwrap_or(7).clamp(1, 90);
    let today = todoist::local_today(tz);
    let end = todoist::end_of_day_utc(today + Duration::days(days), tz);
    let start = todoist::start_of_day_utc(today, tz);
    let rows = circle_chores(&db, &user, false).await?;
    let mut out = Vec::new();
    for r in &rows {
        if let Some(d) = todoist::due_of(r) {
            if d >= start && d < end {
                out.push(chores::chore_json(&db, r, false).await?);
            }
        }
    }
    res_json(Value::Array(out))
}

pub async fn search_chores(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let q = query_param(&req, "q").unwrap_or_default().trim().to_ascii_lowercase();
    let rows = circle_chores(&db, &user, false).await?;
    let mut out = Vec::new();
    for r in &rows {
        let name = db::str_of(r, "name").to_ascii_lowercase();
        let desc = db::str_of(r, "description").to_ascii_lowercase();
        if q.is_empty() || name.contains(&q) || desc.contains(&q) {
            out.push(chores::chore_json(&db, r, false).await?);
        }
    }
    res_json(Value::Array(out))
}

async fn run_filter_query(db: &D1Database, user: &CurrentUser, query_str: &str) -> ApiResult<Vec<Value>> {
    let tz = parse_tz(&user.timezone);
    let rows = circle_chores(db, user, false).await?;
    let mut out = Vec::new();
    for r in &rows {
        let cid = db::i64_of(r, "id");
        let labels = label_names_for(db, cid).await?;
        let pname = project_name_of(db, db::opt_i64(r, "project_id")).await?;
        if todoist::query_matches(
            query_str,
            db::str_of(r, "name"),
            db::str_of(r, "description"),
            db::i64_of(r, "priority"),
            todoist::due_of(r),
            &labels,
            pname.as_deref(),
            tz,
        ) {
            out.push(chores::chore_json(db, r, false).await?);
        }
    }
    Ok(out)
}

/// GET /api/v1/chores/filter?query=... (or POST with {"query": ...})
pub async fn filter_chores(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let query_str = if req.method() == Method::Post {
        let body = body_json(&mut req).await.unwrap_or(Value::Null);
        str_field(&body, "query").unwrap_or_default()
    } else {
        query_param(&req, "query").or_else(|| query_param(&req, "q")).unwrap_or_default()
    };
    let out = run_filter_query(&db, &user, &query_str).await?;
    res_json(Value::Array(out))
}

/// GET /api/v1/filters/:id/chores — evaluate a saved filter (condition list or query string).
pub async fn run_saved_filter(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "filters:read").await?;
    let filter_id = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM filters WHERE id = ?1 AND circle_id = ?2",
        &[json!(filter_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Filter not found"))?;
    if let Some(q) = db::opt_str(&row, "query").filter(|s| !s.trim().is_empty()) {
        let out = run_filter_query(&db, &user, &q).await?;
        return res_json(Value::Array(out));
    }
    // Fall back to the legacy condition list: treat each condition's value as a term.
    let conditions: Vec<Value> = row
        .get("conditions")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        .unwrap_or_default();
    let operator = db::str_of(&row, "operator").to_ascii_uppercase();
    let tz = parse_tz(&user.timezone);
    let rows = circle_chores(&db, &user, false).await?;
    let mut out = Vec::new();
    for r in &rows {
        let cid = db::i64_of(r, "id");
        let labels = label_names_for(&db, cid).await?;
        let pname = project_name_of(&db, db::opt_i64(r, "project_id")).await?;
        let mut results = Vec::new();
        for c in &conditions {
            let term = condition_to_term(c);
            results.push(todoist::query_matches(
                &term,
                db::str_of(r, "name"),
                db::str_of(r, "description"),
                db::i64_of(r, "priority"),
                todoist::due_of(r),
                &labels,
                pname.as_deref(),
                tz,
            ));
        }
        let matched = if results.is_empty() {
            true
        } else if operator == "OR" {
            results.iter().any(|b| *b)
        } else {
            results.iter().all(|b| *b)
        };
        if matched {
            out.push(chores::chore_json(&db, r, false).await?);
        }
    }
    res_json(Value::Array(out))
}

fn condition_to_term(c: &Value) -> String {
    let kind = db::str_of(c, "type");
    let val = c
        .get("value")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    match kind {
        "label" => format!("@{}", val),
        "project" => format!("#{}", val),
        "priority" => {
            let n = val.parse::<i64>().unwrap_or(0);
            match n {
                4 => "p1".into(),
                3 => "p2".into(),
                2 => "p3".into(),
                1 => "p4".into(),
                _ => "p4".into(),
            }
        }
        "due" => {
            if val.to_ascii_lowercase().contains("today") {
                "today".into()
            } else if val.to_ascii_lowercase().contains("overdue") {
                "overdue".into()
            } else {
                val
            }
        }
        _ => val,
    }
}

/// GET /api/v1/chores/paged?limit=&cursor= — cursor-paginated task list.
pub async fn paged_chores(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let limit: i64 = query_param(&req, "limit").and_then(|s| s.parse().ok()).unwrap_or(50).clamp(1, 200);
    let cursor: i64 = query_param(&req, "cursor").and_then(|s| s.parse().ok()).unwrap_or(0);
    let rows = query(
        &db,
        "SELECT * FROM chores WHERE circle_id = ?1 AND is_active = 1 AND id > ?2 ORDER BY id LIMIT ?3",
        &[json!(user.circle_id), json!(cursor), json!(limit + 1)],
    )
    .await?;
    let has_more = rows.len() as i64 > limit;
    let slice = if has_more { &rows[..rows.len() - 1] } else { &rows[..] };
    let mut items = Vec::new();
    for r in slice {
        if chores::can_view_chore(&db, r, &user).await? {
            items.push(chores::chore_json(&db, r, false).await?);
        }
    }
    let next_cursor = slice.last().map(|r| db::i64_of(r, "id")).unwrap_or(cursor);
    ok_json(json!({
        "res": items,
        "items": items,
        "nextCursor": if has_more { Some(next_cursor.to_string()) } else { None },
        "hasMore": has_more,
    }))
}

/// PATCH /api/v1/chores/reorder — body {"orderedIds": [..]} or {"id":..,"position":..}.
pub async fn reorder_chores(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    if let Some(ids) = body.get("orderedIds").and_then(|v| v.as_array()) {
        for (idx, id) in ids.iter().enumerate() {
            if let Some(cid) = id.as_i64().or_else(|| id.as_str().and_then(|s| s.parse().ok())) {
                execute(
                    &db,
                    "UPDATE chores SET sort_order = ?1, board_position = ?1, updated_at = ?2, sync_version = sync_version + 1 WHERE id = ?3 AND circle_id = ?4",
                    &[json!(idx as i64), json!(now_iso()), json!(cid), json!(user.circle_id)],
                )
                .await?;
            }
        }
        return ok_json(json!({ "message": "Order updated" }));
    }
    let cid = i64_field(&body, "id").ok_or_else(|| ApiError::bad_request("Invalid request: id or orderedIds required"))?;
    let position = i64_field(&body, "position").unwrap_or(0);
    let res = execute(
        &db,
        "UPDATE chores SET sort_order = ?1, board_position = ?1, updated_at = ?2, sync_version = sync_version + 1 WHERE id = ?3 AND circle_id = ?4",
        &[json!(position), json!(now_iso()), json!(cid), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Chore not found"));
    }
    ok_json(json!({}))
}

/// GET /api/v1/chores/completed — completed/archived tasks (newest first).
pub async fn completed_chores(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM chores WHERE circle_id = ?1 AND (is_active = 0 OR completed_at IS NOT NULL) ORDER BY COALESCE(completed_at, updated_at) DESC, id DESC LIMIT 200",
        &[json!(user.circle_id)],
    )
    .await?;
    let mut out = Vec::new();
    for r in &rows {
        if chores::can_view_chore(&db, r, &user).await? {
            out.push(chores::chore_json(&db, r, false).await?);
        }
    }
    res_json(Value::Array(out))
}

/// POST /api/v1/chores/:id/restore — restore an archived/completed chore.
pub async fn restore_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let res = execute(
        &db,
        "UPDATE chores SET is_active = 1, status = 0, completed_at = NULL, updated_at = ?1, updated_by = ?2, sync_version = sync_version + 1 WHERE id = ?3 AND circle_id = ?4",
        &[json!(now_iso()), json!(user.id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Chore not found"));
    }
    let row = chores::load_chore_row(&db, chore_id, user.circle_id).await?.unwrap_or(Value::Null);
    ok_json(json!({ "res": chores::chore_json(&db, &row, true).await? }))
}

// ── Reminders ───────────────────────────────────────────────────────────────

fn reminder_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "choreId": db::i64_of(r, "chore_id"),
        "userId": db::i64_of(r, "user_id"),
        "remindAt": r.get("remind_at").cloned().unwrap_or(Value::Null),
        "relativeMinutes": r.get("relative_minutes").cloned().unwrap_or(Value::Null),
        "type": db::str_of(r, "type"),
        "isSent": db::bool_of(r, "is_sent"),
        "createdAt": db::str_of(r, "created_at"),
    })
}

pub async fn list_reminders(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    if chores::load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let rows = query(&db, "SELECT * FROM chore_reminders WHERE chore_id = ?1 ORDER BY remind_at, id", &[json!(chore_id)]).await?;
    res_json(Value::Array(rows.iter().map(reminder_json).collect()))
}

pub async fn create_reminder(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let chore = chores::load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let body = body_json(&mut req).await?;
    let relative = i64_field(&body, "relativeMinutes").or_else(|| i64_field(&body, "minutes"));
    let remind_at = if let Some(at) = str_field(&body, "remindAt") {
        if db::parse_iso(&at).is_none() {
            return Err(ApiError::bad_request("Invalid reminder date"));
        }
        at
    } else if let Some(mins) = relative {
        let base = todoist::due_of(&chore).unwrap_or_else(Utc::now);
        let at = base - Duration::minutes(mins);
        at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    } else {
        return Err(ApiError::bad_request("Invalid request: remindAt or relativeMinutes required"));
    };
    let kind = str_field(&body, "type").unwrap_or_else(|| "notification".into());
    let inserted = execute(
        &db,
        "INSERT INTO chore_reminders (chore_id, circle_id, user_id, remind_at, relative_minutes, type, is_sent, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
        &[
            json!(chore_id),
            json!(user.circle_id),
            json!(user.id),
            json!(remind_at),
            json!(relative),
            json!(kind),
            json!(now_iso()),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM chore_reminders WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    status_json(201, json!({ "res": row.as_ref().map(reminder_json).unwrap_or(Value::Null) }))
}

pub async fn delete_reminder(req: Request, env: Env, id: &str, rid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let reminder_id = parse_id(rid)?;
    let res = execute(
        &db,
        "DELETE FROM chore_reminders WHERE id = ?1 AND chore_id = ?2 AND circle_id = ?3",
        &[json!(reminder_id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Reminder not found"));
    }
    ok_json(json!({}))
}

// ── Comments / activity ─────────────────────────────────────────────────────

fn comment_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "choreId": db::i64_of(r, "chore_id"),
        "userId": db::i64_of(r, "user_id"),
        "content": db::str_of(r, "content"),
        "createdAt": db::str_of(r, "created_at"),
        "updatedAt": r.get("updated_at").cloned().unwrap_or(Value::Null),
    })
}

pub async fn list_comments(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    if chores::load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let rows = query(&db, "SELECT * FROM chore_comments WHERE chore_id = ?1 ORDER BY created_at, id", &[json!(chore_id)]).await?;
    res_json(Value::Array(rows.iter().map(comment_json).collect()))
}

pub async fn create_comment(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let chore = chores::load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let body = body_json(&mut req).await?;
    let content = str_field(&body, "content").or_else(|| str_field(&body, "text")).unwrap_or_default();
    if content.trim().is_empty() {
        return Err(ApiError::bad_request("Invalid request: content is required"));
    }
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO chore_comments (chore_id, circle_id, user_id, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[json!(chore_id), json!(user.circle_id), json!(user.id), json!(content), json!(now)],
    )
    .await?;
    // Notify mentioned users (@username).
    for word in content.split_whitespace() {
        let name = word.trim_start_matches('@').trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-');
        if !word.starts_with('@') || name.is_empty() {
            continue;
        }
        if let Some(target) = first(
            &db,
            "SELECT id FROM users WHERE username = ?1 AND circle_id = ?2",
            &[json!(name), json!(user.circle_id)],
        )
        .await?
        {
            let uid = db::i64_of(&target, "id");
            if uid != user.id {
                let _ = execute(
                    &db,
                    "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at) VALUES (?1, ?2, ?3, '', ?4, 0, 0, ?5, ?5)",
                    &[
                        json!(chore_id),
                        json!(user.circle_id),
                        json!(uid),
                        json!(format!("{} mentioned you on '{}'", user.display_name, db::str_of(&chore, "name"))),
                        json!(now),
                    ],
                )
                .await;
            }
        }
    }
    let row = first(&db, "SELECT * FROM chore_comments WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    status_json(201, json!({ "res": row.as_ref().map(comment_json).unwrap_or(Value::Null) }))
}

pub async fn update_comment(mut req: Request, env: Env, id: &str, cid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let comment_id = parse_id(cid)?;
    let body = body_json(&mut req).await?;
    let content = str_field(&body, "content").or_else(|| str_field(&body, "text")).unwrap_or_default();
    let row = first(
        &db,
        "SELECT * FROM chore_comments WHERE id = ?1 AND chore_id = ?2",
        &[json!(comment_id), json!(chore_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Comment not found"))?;
    if db::i64_of(&row, "user_id") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to edit this comment"));
    }
    execute(
        &db,
        "UPDATE chore_comments SET content = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(content), json!(now_iso()), json!(comment_id)],
    )
    .await?;
    let updated = first(&db, "SELECT * FROM chore_comments WHERE id = ?1", &[json!(comment_id)]).await?;
    ok_json(json!({ "res": updated.as_ref().map(comment_json).unwrap_or(Value::Null) }))
}

pub async fn delete_comment(req: Request, env: Env, id: &str, cid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let comment_id = parse_id(cid)?;
    let row = first(
        &db,
        "SELECT * FROM chore_comments WHERE id = ?1 AND chore_id = ?2",
        &[json!(comment_id), json!(chore_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Comment not found"))?;
    if db::i64_of(&row, "user_id") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to delete this comment"));
    }
    execute(&db, "DELETE FROM chore_comments WHERE id = ?1", &[json!(comment_id)]).await?;
    ok_json(json!({}))
}

// ── Nested subtasks ─────────────────────────────────────────────────────────

pub async fn create_subtask(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    if chores::load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.trim().is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let parent_id = i64_field(&body, "parentId");
    if let Some(pid) = parent_id {
        let parent = first(
            &db,
            "SELECT id FROM sub_tasks WHERE id = ?1 AND chore_id = ?2",
            &[json!(pid), json!(chore_id)],
        )
        .await?;
        if parent.is_none() {
            return Err(ApiError::bad_request("Invalid parentId"));
        }
    }
    let order_id = i64_field(&body, "orderId").unwrap_or_else(|| 0);
    let inserted = execute(
        &db,
        "INSERT INTO sub_tasks (chore_id, order_id, name, completed_at, completed_by, parent_id) VALUES (?1, ?2, ?3, NULL, 0, ?4)",
        &[json!(chore_id), json!(order_id), json!(name), json!(parent_id)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM sub_tasks WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    let out = row
        .map(|s| {
            json!({
                "id": db::i64_of(&s, "id"),
                "choreId": db::i64_of(&s, "chore_id"),
                "orderId": db::i64_of(&s, "order_id"),
                "name": db::str_of(&s, "name"),
                "completedAt": s.get("completed_at").cloned().unwrap_or(Value::Null),
                "completedBy": db::i64_of(&s, "completed_by"),
                "parentId": s.get("parent_id").cloned().unwrap_or(Value::Null),
            })
        })
        .unwrap_or(Value::Null);
    status_json(201, json!({ "res": out }))
}

pub async fn update_subtask(mut req: Request, env: Env, id: &str, sid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let sub_id = parse_id(sid)?;
    if chores::load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name");
    let parent_id = i64_field(&body, "parentId");
    let order_id = i64_field(&body, "orderId");
    let res = execute(
        &db,
        "UPDATE sub_tasks SET name = COALESCE(?1, name), parent_id = COALESCE(?2, parent_id), order_id = COALESCE(?3, order_id) WHERE id = ?4 AND chore_id = ?5",
        &[json!(name), json!(parent_id), json!(order_id), json!(sub_id), json!(chore_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Subtask not found"));
    }
    let row = first(&db, "SELECT * FROM sub_tasks WHERE id = ?1", &[json!(sub_id)]).await?;
    ok_json(json!({ "res": row.map(|s| json!({
        "id": db::i64_of(&s, "id"),
        "orderId": db::i64_of(&s, "order_id"),
        "name": db::str_of(&s, "name"),
        "completedAt": s.get("completed_at").cloned().unwrap_or(Value::Null),
        "completedBy": db::i64_of(&s, "completed_by"),
        "parentId": s.get("parent_id").cloned().unwrap_or(Value::Null),
    })).unwrap_or(Value::Null) }))
}

pub async fn delete_subtask(req: Request, env: Env, id: &str, sid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let sub_id = parse_id(sid)?;
    if chores::load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    // Reparent children to the deleted subtask's parent so the tree stays intact.
    let row = first(
        &db,
        "SELECT * FROM sub_tasks WHERE id = ?1 AND chore_id = ?2",
        &[json!(sub_id), json!(chore_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Subtask not found"))?;
    let parent = row.get("parent_id").cloned().unwrap_or(Value::Null);
    let _ = execute(
        &db,
        "UPDATE sub_tasks SET parent_id = ?1 WHERE parent_id = ?2 AND chore_id = ?3",
        &[parent, json!(sub_id), json!(chore_id)],
    )
    .await;
    execute(&db, "DELETE FROM sub_tasks WHERE id = ?1", &[json!(sub_id)]).await?;
    ok_json(json!({}))
}

// ── Recurring exceptions ────────────────────────────────────────────────────

fn exception_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "choreId": db::i64_of(r, "chore_id"),
        "occurrenceDate": db::str_of(r, "occurrence_date"),
        "action": db::str_of(r, "action"),
        "newDate": r.get("new_date").cloned().unwrap_or(Value::Null),
        "createdAt": db::str_of(r, "created_at"),
    })
}

pub async fn list_exceptions(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    if chores::load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let rows = query(&db, "SELECT * FROM recurrence_exceptions WHERE chore_id = ?1 ORDER BY occurrence_date", &[json!(chore_id)]).await?;
    res_json(Value::Array(rows.iter().map(exception_json).collect()))
}

pub async fn create_exception(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let chore = chores::load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let body = body_json(&mut req).await?;
    let action = str_field(&body, "action").unwrap_or_else(|| "skip".into());
    if !matches!(action.as_str(), "skip" | "move") {
        return Err(ApiError::bad_request("Invalid request: action must be skip or move"));
    }
    let occurrence = str_field(&body, "occurrenceDate").or_else(|| str_field(&body, "date"));
    let occurrence = match occurrence {
        Some(d) => {
            if db::parse_iso(&d).is_none() {
                return Err(ApiError::bad_request("Invalid occurrenceDate"));
            }
            d
        }
        None => chore
            .get("next_due_date")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| ApiError::bad_request("Invalid request: occurrenceDate is required"))?,
    };
    let new_date = str_field(&body, "newDate");
    if action == "move" && new_date.is_none() {
        return Err(ApiError::bad_request("Invalid request: newDate is required for move"));
    }
    let inserted = execute(
        &db,
        "INSERT INTO recurrence_exceptions (chore_id, circle_id, occurrence_date, action, new_date, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(chore_id, occurrence_date) DO UPDATE SET action = excluded.action, new_date = excluded.new_date",
        &[json!(chore_id), json!(user.circle_id), json!(occurrence), json!(action), json!(new_date), json!(now_iso())],
    )
    .await?;
    let row = first(
        &db,
        "SELECT * FROM recurrence_exceptions WHERE chore_id = ?1 AND occurrence_date = ?2",
        &[json!(chore_id), json!(occurrence)],
    )
    .await?;
    let mut out = row.as_ref().map(exception_json).unwrap_or(Value::Null);
    if let Some(id_val) = row.as_ref().map(|r| db::i64_of(r, "id")) {
        let _ = inserted;
        out["id"] = json!(id_val);
    }
    status_json(201, json!({ "res": out }))
}

pub async fn delete_exception(req: Request, env: Env, id: &str, eid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let e_id = parse_id(eid)?;
    let res = execute(
        &db,
        "DELETE FROM recurrence_exceptions WHERE id = ?1 AND chore_id = ?2 AND circle_id = ?3",
        &[json!(e_id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Exception not found"));
    }
    ok_json(json!({}))
}

// ── Bulk operations ─────────────────────────────────────────────────────────

fn ids_from_body(body: &Value) -> Vec<i64> {
    body.get("ids")
        .or_else(|| body.get("choreIds"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
                .collect()
        })
        .unwrap_or_default()
}

pub async fn bulk_delete(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:delete").await?;
    let body = body_json(&mut req).await?;
    let ids = ids_from_body(&body);
    if ids.is_empty() {
        return Err(ApiError::bad_request("Invalid request: ids are required"));
    }
    let now = now_iso();
    let mut count = 0i64;
    for cid in ids {
        let res = execute(
            &db,
            "UPDATE chores SET is_active = 0, completed_at = COALESCE(completed_at, ?1), updated_at = ?1, updated_by = ?2, sync_version = sync_version + 1 WHERE id = ?3 AND circle_id = ?4",
            &[json!(now), json!(user.id), json!(cid), json!(user.circle_id)],
        )
        .await?;
        count += res.changes;
    }
    ok_json(json!({ "res": { "updated": count } }))
}

pub async fn bulk_update(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    let ids = ids_from_body(&body);
    if ids.is_empty() {
        return Err(ApiError::bad_request("Invalid request: ids are required"));
    }
    let now = now_iso();
    let priority = i64_field(&body, "priority");
    let project_id = i64_field(&body, "projectId");
    let section_id = i64_field(&body, "sectionId");
    let due_date = str_field(&body, "dueDate").or_else(|| str_field(&body, "nextDueDate"));
    let assignee = i64_field(&body, "assignedTo").or_else(|| i64_field(&body, "assignee"));
    let is_active = bool_field(&body, "isActive");
    let mut count = 0i64;
    for cid in ids {
        let res = execute(
            &db,
            "UPDATE chores SET priority = COALESCE(?1, priority), project_id = COALESCE(?2, project_id), section_id = COALESCE(?3, section_id), next_due_date = COALESCE(?4, next_due_date), assigned_to = COALESCE(?5, assigned_to), is_active = COALESCE(?6, is_active), updated_at = ?7, updated_by = ?8, sync_version = sync_version + 1 WHERE id = ?9 AND circle_id = ?10",
            &[
                json!(priority),
                json!(project_id),
                json!(section_id),
                json!(due_date),
                json!(assignee),
                json!(is_active.map(|b| if b { 1 } else { 0 })),
                json!(now),
                json!(user.id),
                json!(cid),
                json!(user.circle_id),
            ],
        )
        .await?;
        count += res.changes;
        if let Some(pid) = project_id {
            if res.changes > 0 {
                let _ = execute(
                    &db,
                    "UPDATE chores SET is_inbox = 0 WHERE id = ?1",
                    &[json!(cid)],
                )
                .await;
                let _ = pid;
            }
        }
    }
    ok_json(json!({ "res": { "updated": count } }))
}

pub async fn bulk_move(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    let ids = ids_from_body(&body);
    if ids.is_empty() {
        return Err(ApiError::bad_request("Invalid request: ids are required"));
    }
    let project_id = i64_field(&body, "projectId");
    let section_id = i64_field(&body, "sectionId");
    let now = now_iso();
    let mut count = 0i64;
    for cid in ids {
        let res = execute(
            &db,
            "UPDATE chores SET project_id = ?1, section_id = ?2, is_inbox = CASE WHEN ?1 IS NULL THEN is_inbox ELSE 0 END, updated_at = ?3, updated_by = ?4, sync_version = sync_version + 1 WHERE id = ?5 AND circle_id = ?6",
            &[json!(project_id), json!(section_id), json!(now), json!(user.id), json!(cid), json!(user.circle_id)],
        )
        .await?;
        count += res.changes;
    }
    ok_json(json!({ "res": { "updated": count } }))
}

pub async fn bulk_label(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    let ids = ids_from_body(&body);
    if ids.is_empty() {
        return Err(ApiError::bad_request("Invalid request: ids are required"));
    }
    let label_ids: Vec<i64> = body
        .get("labelIds")
        .or_else(|| body.get("labels"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_i64().or_else(|| x.get("id").and_then(|i| i.as_i64())))
                .collect()
        })
        .unwrap_or_default();
    let mode = str_field(&body, "mode").unwrap_or_else(|| "add".into());
    let mut count = 0i64;
    for cid in ids {
        let exists = chores::load_chore_row(&db, cid, user.circle_id).await?;
        if exists.is_none() {
            continue;
        }
        if mode == "remove" || mode == "set" {
            if mode == "set" && label_ids.is_empty() {
                execute(&db, "DELETE FROM chore_labels WHERE chore_id = ?1", &[json!(cid)]).await?;
            } else {
                for lid in &label_ids {
                    execute(
                        &db,
                        "DELETE FROM chore_labels WHERE chore_id = ?1 AND label_id = ?2",
                        &[json!(cid), json!(lid)],
                    )
                    .await?;
                }
            }
        }
        if mode == "add" || mode == "set" {
            for lid in &label_ids {
                execute(
                    &db,
                    "INSERT OR IGNORE INTO chore_labels (chore_id, label_id, user_id) VALUES (?1, ?2, ?3)",
                    &[json!(cid), json!(lid), json!(user.id)],
                )
                .await?;
            }
        }
        count += 1;
    }
    ok_json(json!({ "res": { "updated": count } }))
}

// ── Favorites ───────────────────────────────────────────────────────────────

fn favorite_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "entityType": db::str_of(r, "entity_type"),
        "entityId": db::i64_of(r, "entity_id"),
        "createdAt": db::str_of(r, "created_at"),
    })
}

pub async fn list_favorites(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let rows = query(&db, "SELECT * FROM favorites WHERE user_id = ?1 ORDER BY id", &[json!(user.id)]).await?;
    res_json(Value::Array(rows.iter().map(favorite_json).collect()))
}

pub async fn add_favorite(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let body = body_json(&mut req).await?;
    let entity_type = str_field(&body, "entityType").or_else(|| str_field(&body, "type")).unwrap_or_default();
    let entity_id = i64_field(&body, "entityId").or_else(|| i64_field(&body, "id")).unwrap_or(0);
    if !matches!(entity_type.as_str(), "project" | "label" | "filter" | "chore") || entity_id == 0 {
        return Err(ApiError::bad_request("Invalid request: entityType and entityId are required"));
    }
    execute(
        &db,
        "INSERT OR IGNORE INTO favorites (user_id, circle_id, entity_type, entity_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[json!(user.id), json!(user.circle_id), json!(entity_type), json!(entity_id), json!(now_iso())],
    )
    .await?;
    let row = first(
        &db,
        "SELECT * FROM favorites WHERE user_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
        &[json!(user.id), json!(entity_type), json!(entity_id)],
    )
    .await?;
    status_json(201, json!({ "res": row.as_ref().map(favorite_json).unwrap_or(Value::Null) }))
}

pub async fn remove_favorite(req: Request, env: Env, entity_type: &str, entity_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let eid = parse_id(entity_id)?;
    execute(
        &db,
        "DELETE FROM favorites WHERE user_id = ?1 AND entity_type = ?2 AND entity_id = ?3",
        &[json!(user.id), json!(entity_type), json!(eid)],
    )
    .await?;
    ok_json(json!({}))
}

// ── Project members / permissions ───────────────────────────────────────────

fn member_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "projectId": db::i64_of(r, "project_id"),
        "userId": db::i64_of(r, "user_id"),
        "addedBy": db::i64_of(r, "added_by"),
        "createdAt": db::str_of(r, "created_at"),
    })
}

async fn load_project(db: &D1Database, user: &CurrentUser, id: i64) -> ApiResult<Value> {
    first(
        db,
        "SELECT * FROM projects WHERE id = ?1 AND circle_id = ?2",
        &[json!(id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Project not found"))
}

pub async fn list_project_members(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:read").await?;
    let project_id = parse_id(id)?;
    let _project = load_project(&db, &user, project_id).await?;
    let rows = query(&db, "SELECT * FROM project_members WHERE project_id = ?1 ORDER BY id", &[json!(project_id)]).await?;
    res_json(Value::Array(rows.iter().map(member_json).collect()))
}

pub async fn add_project_member(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let project = load_project(&db, &user, project_id).await?;
    if db::i64_of(&project, "created_by") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to manage this project"));
    }
    let body = body_json(&mut req).await?;
    let member_id = i64_field(&body, "userId").or_else(|| i64_field(&body, "id")).unwrap_or(0);
    if member_id == 0 {
        return Err(ApiError::bad_request("Invalid request: userId is required"));
    }
    let in_circle = first(
        &db,
        "SELECT 1 AS x FROM user_circles WHERE user_id = ?1 AND circle_id = ?2 AND is_active = 1",
        &[json!(member_id), json!(user.circle_id)],
    )
    .await?;
    if in_circle.is_none() {
        return Err(ApiError::bad_request("User is not in this circle"));
    }
    execute(
        &db,
        "INSERT OR IGNORE INTO project_members (project_id, user_id, circle_id, added_by, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[json!(project_id), json!(member_id), json!(user.circle_id), json!(user.id), json!(now_iso())],
    )
    .await?;
    let row = first(
        &db,
        "SELECT * FROM project_members WHERE project_id = ?1 AND user_id = ?2",
        &[json!(project_id), json!(member_id)],
    )
    .await?;
    status_json(201, json!({ "res": row.as_ref().map(member_json).unwrap_or(Value::Null) }))
}

pub async fn remove_project_member(req: Request, env: Env, id: &str, user_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let member_id = parse_id(user_id)?;
    let project = load_project(&db, &user, project_id).await?;
    if db::i64_of(&project, "created_by") != user.id && !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("You do not have permission to manage this project"));
    }
    execute(
        &db,
        "DELETE FROM project_members WHERE project_id = ?1 AND user_id = ?2",
        &[json!(project_id), json!(member_id)],
    )
    .await?;
    ok_json(json!({}))
}

// ── Project duplicate and templates ─────────────────────────────────────────

async fn create_project_copy(db: &D1Database, user: &CurrentUser, source: &Value, name_suffix: &str, copy_chores: bool) -> ApiResult<i64> {
    let now = now_iso();
    let source_id = db::i64_of(source, "id");
    let name = format!("{}{}", db::str_of(source, "name"), name_suffix);
    let inserted = execute(
        db,
        "INSERT INTO projects (name, description, color, icon, circle_id, created_by, created_at, is_default, is_private, shared_with_members) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, 0)",
        &[
            json!(name),
            json!(db::opt_str(source, "description")),
            json!(db::opt_str(source, "color")),
            json!(db::opt_str(source, "icon")),
            json!(user.circle_id),
            json!(user.id),
            json!(now),
        ],
    )
    .await?;
    let new_id = inserted.last_row_id;
    let sections = query(db, "SELECT * FROM project_sections WHERE project_id = ?1 ORDER BY position, id", &[json!(source_id)]).await?;
    for s in &sections {
        let _ = execute(
            db,
            "INSERT INTO project_sections (project_id, circle_id, name, position, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            &[json!(new_id), json!(user.circle_id), json!(db::str_of(s, "name")), json!(db::i64_of(s, "position")), json!(now)],
        )
        .await;
    }
    if copy_chores {
        let chores_rows = query(db, "SELECT * FROM chores WHERE project_id = ?1 AND is_active = 1 ORDER BY id", &[json!(source_id)]).await?;
        for c in &chores_rows {
            let cname = db::str_of(c, "name");
            let ins = execute(
                db,
                "INSERT INTO chores (name, frequency_type, frequency, frequency_meta_v2, is_rolling, assign_strategy, is_active, notification, circle_id, created_at, updated_at, created_by, updated_by, status, priority, points, description, require_approval, is_private, project_id, board_position, sync_version, start_date, deadline, duration_minutes) VALUES (?1, ?2, ?3, ?4, ?5, 'no_assignee', 1, 0, ?6, ?7, ?7, ?8, ?8, 0, ?9, ?10, ?11, 0, 0, ?12, ?13, 0, ?14, ?15, ?16)",
                &[
                    json!(cname),
                    json!(db::str_of(c, "frequency_type")),
                    json!(db::i64_of(c, "frequency")),
                    json!(db::opt_str(c, "frequency_meta_v2")),
                    db::int_bool(db::bool_of(c, "is_rolling")),
                    json!(user.circle_id),
                    json!(now),
                    json!(user.id),
                    json!(db::i64_of(c, "priority")),
                    json!(db::opt_i64(c, "points")),
                    json!(db::opt_str(c, "description")),
                    json!(new_id),
                    json!(db::i64_of(c, "board_position")),
                    json!(db::opt_str(c, "start_date")),
                    json!(db::opt_str(c, "deadline")),
                    json!(db::opt_i64(c, "duration_minutes")),
                ],
            )
            .await?;
            let new_chore_id = ins.last_row_id;
            let subs = query(db, "SELECT * FROM sub_tasks WHERE chore_id = ?1 ORDER BY order_id, id", &[json!(db::i64_of(c, "id"))]).await?;
            for sub in &subs {
                let _ = execute(
                    db,
                    "INSERT INTO sub_tasks (chore_id, order_id, name, completed_by, parent_id) VALUES (?1, ?2, ?3, 0, ?4)",
                    &[json!(new_chore_id), json!(db::i64_of(sub, "order_id")), json!(db::str_of(sub, "name")), json!(db::opt_i64(sub, "parent_id"))],
                )
                .await;
            }
        }
    }
    Ok(new_id)
}

pub async fn duplicate_project(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let project_id = parse_id(id)?;
    let project = load_project(&db, &user, project_id).await?;
    let new_id = create_project_copy(&db, &user, &project, " (copy)", true).await?;
    let row = first(&db, "SELECT * FROM projects WHERE id = ?1", &[json!(new_id)]).await?;
    res_json(row.map(|r| json!({
        "id": db::i64_of(&r, "id"),
        "name": db::str_of(&r, "name"),
        "createdBy": db::i64_of(&r, "created_by"),
    })).unwrap_or(Value::Null))
}

fn template_json(r: &Value) -> Value {
    json!({
        "id": db::i64_of(r, "id"),
        "name": db::str_of(r, "name"),
        "description": r.get("description").cloned().unwrap_or(Value::Null),
        "data": r.get("data").and_then(|v| v.as_str()).and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null),
        "createdBy": db::i64_of(r, "created_by"),
        "createdAt": db::str_of(r, "created_at"),
    })
}

pub async fn list_templates(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:read").await?;
    let rows = query(&db, "SELECT * FROM project_templates WHERE circle_id = ?1 ORDER BY id DESC", &[json!(user.circle_id)]).await?;
    res_json(Value::Array(rows.iter().map(template_json).collect()))
}

/// POST /api/v1/projects/templates — body { name, description?, projectId? } or { name, data }.
pub async fn create_template(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let body = body_json(&mut req).await?;
    let name = str_field(&body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let data = if let Some(pid) = i64_field(&body, "projectId") {
        let project = load_project(&db, &user, pid).await?;
        let sections = query(&db, "SELECT name, position FROM project_sections WHERE project_id = ?1 ORDER BY position, id", &[json!(pid)]).await?;
        let chores_rows = query(&db, "SELECT name, frequency_type, frequency, priority, description, points, duration_minutes FROM chores WHERE project_id = ?1 AND is_active = 1 ORDER BY id", &[json!(pid)]).await?;
        json!({
            "project": {
                "name": db::str_of(&project, "name"),
                "description": db::opt_str(&project, "description"),
                "color": db::opt_str(&project, "color"),
                "icon": db::opt_str(&project, "icon"),
            },
            "sections": sections.iter().map(|s| json!({ "name": db::str_of(s, "name"), "position": db::i64_of(s, "position") })).collect::<Vec<_>>(),
            "chores": chores_rows.iter().map(|c| json!({
                "name": db::str_of(c, "name"),
                "frequencyType": db::str_of(c, "frequency_type"),
                "frequency": db::i64_of(c, "frequency"),
                "priority": db::i64_of(c, "priority"),
                "description": db::opt_str(c, "description"),
                "points": db::opt_i64(c, "points"),
                "durationMinutes": db::opt_i64(c, "duration_minutes"),
            })).collect::<Vec<_>>(),
        })
    } else {
        body.get("data").cloned().unwrap_or_else(|| json!({}))
    };
    let inserted = execute(
        &db,
        "INSERT INTO project_templates (circle_id, created_by, name, description, data, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        &[
            json!(user.circle_id),
            json!(user.id),
            json!(name),
            json!(str_field(&body, "description")),
            json!(data.to_string()),
            json!(now_iso()),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM project_templates WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    status_json(201, json!({ "res": row.as_ref().map(template_json).unwrap_or(Value::Null) }))
}

pub async fn delete_template(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let tid = parse_id(id)?;
    let res = execute(
        &db,
        "DELETE FROM project_templates WHERE id = ?1 AND circle_id = ?2 AND (created_by = ?3 OR ?4 = 1)",
        &[json!(tid), json!(user.circle_id), json!(user.id), db::int_bool(user.is_admin_or_manager())],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Template not found"));
    }
    ok_json(json!({}))
}

pub async fn project_from_template(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "projects:write").await?;
    let tid = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM project_templates WHERE id = ?1 AND circle_id = ?2",
        &[json!(tid), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Template not found"))?;
    let data: Value = row
        .get("data")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| json!({}));
    let now = now_iso();
    let project_name = data
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(db::str_of(&row, "name"))
        .to_string();
    let inserted = execute(
        &db,
        "INSERT INTO projects (name, description, color, icon, circle_id, created_by, created_at, is_default, is_private, shared_with_members) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, 0)",
        &[
            json!(project_name),
            json!(data.get("project").and_then(|p| p.get("description")).cloned().unwrap_or(Value::Null)),
            json!(data.get("project").and_then(|p| p.get("color")).cloned().unwrap_or(Value::Null)),
            json!(data.get("project").and_then(|p| p.get("icon")).cloned().unwrap_or(Value::Null)),
            json!(user.circle_id),
            json!(user.id),
            json!(now),
        ],
    )
    .await?;
    let project_id = inserted.last_row_id;
    let mut section_ids = Vec::new();
    if let Some(sections) = data.get("sections").and_then(|v| v.as_array()) {
        for (idx, s) in sections.iter().enumerate() {
            let sname = s.get("name").and_then(|v| v.as_str()).unwrap_or("Section");
            let pos = s.get("position").and_then(|v| v.as_i64()).unwrap_or(idx as i64);
            let sec = execute(
                &db,
                "INSERT INTO project_sections (project_id, circle_id, name, position, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                &[json!(project_id), json!(user.circle_id), json!(sname), json!(pos), json!(now)],
            )
            .await?;
            section_ids.push(sec.last_row_id);
        }
    }
    let mut chore_ids = Vec::new();
    if let Some(list) = data.get("chores").and_then(|v| v.as_array()) {
        for c in list {
            let body = json!({
                "name": c.get("name").and_then(|v| v.as_str()).unwrap_or("Task"),
                "frequencyType": c.get("frequencyType").and_then(|v| v.as_str()).unwrap_or("once"),
                "frequency": c.get("frequency").and_then(|v| v.as_i64()).unwrap_or(1),
                "priority": c.get("priority").and_then(|v| v.as_i64()).unwrap_or(0),
                "description": c.get("description").cloned().unwrap_or(Value::Null),
                "points": c.get("points").cloned().unwrap_or(Value::Null),
                "durationMinutes": c.get("durationMinutes").cloned().unwrap_or(Value::Null),
                "projectId": project_id,
                "sectionId": section_ids.first().cloned(),
            });
            let cid = chores::insert_chore_from_body(&db, &user, &body, true).await?;
            chore_ids.push(cid);
        }
    }
    ok_json(json!({ "res": { "id": project_id, "name": project_name, "choreIds": chore_ids } }))
}

// ── Karma and daily goal ────────────────────────────────────────────────────

pub async fn get_karma(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let rows = query(
        &db,
        "SELECT performed_at, points, status FROM chore_histories WHERE completed_by = ?1 AND status = 1 ORDER BY performed_at",
        &[json!(user.id)],
    )
    .await?;
    let tz = parse_tz(&user.timezone);
    let mut day_points: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    let mut total_points = 0i64;
    let mut completions = 0i64;
    for r in &rows {
        let Some(dt) = db::parse_iso(db::str_of(r, "performed_at")) else { continue };
        let day = dt.with_timezone(&tz).date_naive().format("%Y-%m-%d").to_string();
        let pts = db::opt_i64(r, "points").unwrap_or(0);
        total_points += pts;
        completions += 1;
        *day_points.entry(day).or_insert(0) += 1;
    }
    let today = todoist::local_today(tz);
    let mut current_streak = 0i64;
    let mut cursor = today;
    if !day_points.contains_key(&cursor.format("%Y-%m-%d").to_string()) {
        cursor = today - Duration::days(1);
    }
    while day_points.contains_key(&cursor.format("%Y-%m-%d").to_string()) {
        current_streak += 1;
        cursor = cursor - Duration::days(1);
    }
    let mut longest_streak = 0i64;
    let mut run = 0i64;
    let mut prev: Option<chrono::NaiveDate> = None;
    for day in day_points.keys() {
        let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok();
        if let Some(d) = date {
            if let Some(p) = prev {
                if d == p + Duration::days(1) {
                    run += 1;
                } else {
                    run = 1;
                }
            } else {
                run = 1;
            }
            prev = Some(d);
            if run > longest_streak {
                longest_streak = run;
            }
        }
    }
    let today_key = today.format("%Y-%m-%d").to_string();
    let completed_today = *day_points.get(&today_key).unwrap_or(&0);
    let goal_row = first(&db, "SELECT daily_goal FROM user_goals WHERE user_id = ?1", &[json!(user.id)]).await?;
    let daily_goal = goal_row.map(|r| db::i64_of(&r, "daily_goal")).unwrap_or(0);
    ok_json(json!({
        "res": {
            "points": total_points,
            "completions": completions,
            "currentStreak": current_streak,
            "longestStreak": longest_streak,
            "completedToday": completed_today,
            "dailyGoal": daily_goal,
            "goalMet": daily_goal > 0 && completed_today >= daily_goal,
            "days": day_points,
            "level": (total_points / 100).max(0),
        }
    }))
}

pub async fn get_goal(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(&db, "SELECT * FROM user_goals WHERE user_id = ?1", &[json!(user.id)]).await?;
    ok_json(json!({ "res": { "dailyGoal": row.map(|r| db::i64_of(&r, "daily_goal")).unwrap_or(0) } }))
}

pub async fn set_goal(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let goal = i64_field(&body, "dailyGoal").or_else(|| i64_field(&body, "goal")).unwrap_or(0).clamp(0, 1000);
    execute(
        &db,
        "INSERT INTO user_goals (user_id, daily_goal, updated_at) VALUES (?1, ?2, ?3) ON CONFLICT(user_id) DO UPDATE SET daily_goal = excluded.daily_goal, updated_at = excluded.updated_at",
        &[json!(user.id), json!(goal), json!(now_iso())],
    )
    .await?;
    ok_json(json!({ "res": { "dailyGoal": goal } }))
}

// ── Outgoing webhooks ───────────────────────────────────────────────────────

fn sign_body(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(body.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

async fn webhook_secret(env: &Env) -> String {
    if let Ok(s) = env.secret("WEBHOOK_SIGNING_SECRET") {
        let v = s.to_string();
        if !v.is_empty() {
            return v;
        }
    }
    env.var("WEBHOOK_SIGNING_SECRET").map(|v| v.to_string()).unwrap_or_default()
}

pub async fn emit_webhook(db: &D1Database, env: &Env, circle_id: i64, event_type: &str, payload: Value) -> ApiResult<()> {
    let Some(circle) = first(db, "SELECT webhook_url FROM circles WHERE id = ?1", &[json!(circle_id)]).await? else {
        return Ok(());
    };
    let url = db::str_of(&circle, "webhook_url").to_string();
    if url.is_empty() {
        return Ok(());
    }
    let body = json!({
        "event": event_type,
        "timestamp": now_iso(),
        "data": payload,
    })
    .to_string();
    let secret = webhook_secret(env).await;
    let signature = if secret.is_empty() { String::new() } else { sign_body(&secret, &body) };
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.push(("X-Donetick-Event".to_string(), event_type.to_string()));
    if !signature.is_empty() {
        headers.push(("X-Donetick-Signature".to_string(), format!("sha256={signature}")));
    }
    let res = crate::httpc::request(Method::Post, &url, headers, Some(body.clone())).await;
    let (status_code, response_body, success) = match res {
        Ok(r) => (Some(r.status as i64), Some(r.text.chars().take(500).collect::<String>()), (200..300).contains(&r.status)),
        Err(e) => (None, Some(e.message), false),
    };
    let inserted = execute(
        db,
        "INSERT INTO webhook_deliveries (circle_id, event_type, url, payload, signature, status_code, response_body, attempt, success, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9)",
        &[
            json!(circle_id),
            json!(event_type),
            json!(url),
            json!(body),
            json!(signature),
            json!(status_code),
            json!(response_body),
            db::int_bool(success),
            json!(now_iso()),
        ],
    )
    .await?;
    if !success && inserted.last_row_id > 0 {
        let _ = crate::notify::enqueue_webhook(env, inserted.last_row_id).await;
    }
    Ok(())
}

/// Retry a failed webhook delivery from the queue consumer.
pub async fn process_webhook_retry(env: &Env, db: &D1Database, delivery_id: i64) -> bool {
    let _ = env;
    let Ok(Some(row)) = first(db, "SELECT * FROM webhook_deliveries WHERE id = ?1", &[json!(delivery_id)]).await else {
        return true;
    };
    if db::bool_of(&row, "success") {
        return true;
    }
    let url = db::str_of(&row, "url").to_string();
    let body = db::str_of(&row, "payload").to_string();
    let event = db::str_of(&row, "event_type").to_string();
    let circle_id = db::i64_of(&row, "circle_id");
    let signature = db::str_of(&row, "signature").to_string();
    let mut headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("X-Donetick-Event".to_string(), event.clone()),
    ];
    if !signature.is_empty() {
        headers.push(("X-Donetick-Signature".to_string(), format!("sha256={signature}")));
    }
    let res = crate::httpc::request(Method::Post, &url, headers, Some(body.clone())).await;
    let (status_code, response_body, success) = match res {
        Ok(r) => (Some(r.status as i64), Some(r.text.chars().take(500).collect::<String>()), (200..300).contains(&r.status)),
        Err(e) => (None, Some(e.message), false),
    };
    let attempt = db::i64_of(&row, "attempt") + 1;
    let _ = execute(
        db,
        "INSERT INTO webhook_deliveries (circle_id, event_type, url, payload, signature, status_code, response_body, attempt, success, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        &[
            json!(circle_id),
            json!(event),
            json!(url),
            json!(body),
            json!(signature),
            json!(status_code),
            json!(response_body),
            json!(attempt),
            db::int_bool(success),
            json!(now_iso()),
        ],
    )
    .await;
    success
}

pub async fn list_webhook_deliveries(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM webhook_deliveries WHERE circle_id = ?1 ORDER BY id DESC LIMIT 100",
        &[json!(user.circle_id)],
    )
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": db::i64_of(r, "id"),
                "event": db::str_of(r, "event_type"),
                "url": db::str_of(r, "url"),
                "statusCode": r.get("status_code").cloned().unwrap_or(Value::Null),
                "responseBody": r.get("response_body").cloned().unwrap_or(Value::Null),
                "attempt": db::i64_of(r, "attempt"),
                "success": db::bool_of(r, "success"),
                "createdAt": db::str_of(r, "created_at"),
            })
        })
        .collect();
    res_json(Value::Array(out))
}

pub async fn replay_webhook(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let delivery_id = parse_id(id)?;
    let row = first(
        &db,
        "SELECT * FROM webhook_deliveries WHERE id = ?1 AND circle_id = ?2",
        &[json!(delivery_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Delivery not found"))?;
    let url = db::str_of(&row, "url").to_string();
    let body = db::str_of(&row, "payload").to_string();
    let event = db::str_of(&row, "event_type").to_string();
    let secret = webhook_secret(&env).await;
    let signature = if secret.is_empty() { String::new() } else { sign_body(&secret, &body) };
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    headers.push(("X-Donetick-Event".to_string(), event.clone()));
    if !signature.is_empty() {
        headers.push(("X-Donetick-Signature".to_string(), format!("sha256={signature}")));
    }
    let res = crate::httpc::request(Method::Post, &url, headers, Some(body.clone())).await;
    let (status_code, response_body, success) = match res {
        Ok(r) => (Some(r.status as i64), Some(r.text.chars().take(500).collect::<String>()), (200..300).contains(&r.status)),
        Err(e) => (None, Some(e.message), false),
    };
    let attempt = db::i64_of(&row, "attempt") + 1;
    execute(
        &db,
        "INSERT INTO webhook_deliveries (circle_id, event_type, url, payload, signature, status_code, response_body, attempt, success, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        &[
            json!(user.circle_id),
            json!(event),
            json!(url),
            json!(body),
            json!(signature),
            json!(status_code),
            json!(response_body),
            json!(attempt),
            db::int_bool(success),
            json!(now_iso()),
        ],
    )
    .await?;
    ok_json(json!({ "res": { "statusCode": status_code, "success": success } }))
}

pub async fn test_webhook(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    emit_webhook(&db, &env, user.circle_id, "ping", json!({ "message": "Test webhook", "userId": user.id })).await?;
    ok_json(json!({ "message": "Webhook delivery attempted" }))
}

// ── Inbound email-to-task ───────────────────────────────────────────────────

/// POST /api/v1/inbound/email — header `X-Inbound-Secret` must match INBOUND_EMAIL_SECRET.
pub async fn inbound_email(mut req: Request, env: Env) -> ApiResult<Response> {
    let configured = env
        .secret("INBOUND_EMAIL_SECRET")
        .map(|s| s.to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env.var("INBOUND_EMAIL_SECRET").ok().map(|v| v.to_string()))
        .unwrap_or_default();
    if configured.is_empty() {
        return Err(ApiError::new(503, "Inbound email is not configured"));
    }
    let provided = req
        .headers()
        .get("X-Inbound-Secret")
        .ok()
        .flatten()
        .unwrap_or_default();
    if provided != configured {
        return Err(ApiError::unauthorized("Invalid inbound secret"));
    }
    let body = body_json(&mut req).await?;
    let from = str_field(&body, "from").or_else(|| str_field(&body, "sender")).unwrap_or_default();
    let subject = str_field(&body, "subject").unwrap_or_else(|| "New task".into());
    let text = str_field(&body, "body").or_else(|| str_field(&body, "text")).unwrap_or_default();
    let to = str_field(&body, "to").unwrap_or_default();

    let db = db::database(&env)?;
    let Some(chore_id) = create_task_from_inbound(&env, &from, &to, &subject, &text).await? else {
        return Err(ApiError::not_found("No user matches this email address"));
    };
    let chore = first(&db, "SELECT * FROM chores WHERE id = ?1", &[json!(chore_id)]).await?;
    let out = match chore {
        Some(r) => chores::chore_json(&db, &r, false).await?,
        None => json!({ "id": chore_id }),
    };
    status_json(201, json!({ "res": out }))
}

/// Create an inbox chore from an inbound email. Used by both the HTTP endpoint
/// and the Cloudflare Email Workers handler.
pub async fn create_task_from_inbound(
    env: &Env,
    from: &str,
    to: &str,
    subject: &str,
    text: &str,
) -> ApiResult<Option<i64>> {
    let db = db::database(env)?;
    // Find the user by sender or recipient email.
    let user_row = first(
        &db,
        "SELECT * FROM users WHERE (email = ?1 AND email != '') OR (email = ?2 AND email != '') LIMIT 1",
        &[json!(from.to_ascii_lowercase()), json!(to.to_ascii_lowercase())],
    )
    .await?;
    let Some(row) = user_row else {
        return Ok(None);
    };
    let role_row = first(
        &db,
        "SELECT role FROM user_circles WHERE user_id = ?1 AND circle_id = ?2",
        &[json!(db::i64_of(&row, "id")), json!(db::i64_of(&row, "circle_id"))],
    )
    .await?;
    let role = role_row.map(|r| db::str_of(&r, "role").to_string()).unwrap_or_else(|| "member".into());
    let user = CurrentUser {
        id: db::i64_of(&row, "id"),
        username: db::str_of(&row, "username").to_string(),
        display_name: db::str_of(&row, "display_name").to_string(),
        email: db::str_of(&row, "email").to_string(),
        circle_id: db::i64_of(&row, "circle_id"),
        timezone: db::str_of(&row, "timezone").to_string(),
        image: db::str_of(&row, "image").to_string(),
        role,
        disabled: db::bool_of(&row, "disabled"),
        mfa_enabled: db::bool_of(&row, "mfa_enabled"),
        api_token_id: None,
        api_scopes: vec![],
    };
    let insert_body = json!({
        "name": if subject.trim().is_empty() { "New task" } else { subject.trim() },
        "description": text,
        "frequencyType": "once",
        "frequency": 1,
        "isInbox": true,
    });
    let chore_id = chores::insert_chore_from_body(&db, &user, &insert_body, true).await?;
    Ok(Some(chore_id))
}

/// Extract the subject and plain-text body from a raw RFC 822 email message.
pub fn parse_raw_email(raw: &str) -> (String, String) {
    let (headers, body) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .unwrap_or(("", raw));
    let mut subject = String::new();
    let mut boundary = String::new();
    for line in headers.lines() {
        let lower = line.to_lowercase();
        if lower.starts_with("subject:") {
            subject = line[8..].trim().to_string();
        } else if let Some(idx) = lower.find("boundary=") {
            let rest = &line[idx + 9..];
            boundary = rest.trim().trim_matches('"').trim_end_matches(';').to_string();
        }
    }
    let mut text = body.to_string();
    if !boundary.is_empty() && body.contains(&boundary) {
        for part in body.split(&format!("--{boundary}")) {
            let lower = part.to_lowercase();
            if lower.contains("content-type: text/plain") {
                if let Some((_, part_body)) = part.split_once("\r\n\r\n").or_else(|| part.split_once("\n\n")) {
                    text = part_body.trim().to_string();
                    break;
                }
            }
        }
    }
    (subject, text.trim().to_string())
}

#[allow(dead_code)]
fn _unused(_: DateTime<Utc>) {}
