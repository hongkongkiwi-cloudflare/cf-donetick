use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::recurrence::{self, FrequencyMetadata};
use crate::routes::{
    auth_user, body_json, bool_field, circles, i64_field, ok_json, parse_id, query_param,
    res_json, str_field,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use worker::*;

const VALID_FREQUENCY_TYPES: &[&str] = &[
    "once", "daily", "weekly", "monthly", "yearly", "adaptive", "interval",
    "days_of_the_week", "day_of_the_month", "trigger", "no_repeat", "always",
];

const VALID_STRATEGIES: &[&str] = &[
    "no_assignee", "least_assigned", "least_completed", "random",
    "keep_last_assigned", "random_except_last_assigned", "round_robin",
];

fn parse_json_field(row: &Value, key: &str) -> Value {
    match row.get(key) {
        Some(Value::String(s)) if !s.is_empty() => serde_json::from_str(s).unwrap_or(Value::Null),
        Some(Value::Null) | None => Value::Null,
        Some(other) => other.clone(),
    }
}

pub async fn load_chore_row(db: &D1Database, id: i64, circle_id: i64) -> ApiResult<Option<Value>> {
    first(
        db,
        "SELECT * FROM chores WHERE id = ?1 AND circle_id = ?2",
        &[json!(id), json!(circle_id)],
    )
    .await
}

pub async fn chore_json(db: &D1Database, row: &Value, include_subtasks: bool) -> ApiResult<Value> {
    let id = db::i64_of(row, "id");
    let assignees = query(db, "SELECT user_id FROM chore_assignees WHERE chore_id = ?1", &[json!(id)]).await?;
    let labels = query(
        db,
        "SELECT l.* FROM labels l JOIN chore_labels cl ON cl.label_id = l.id WHERE cl.chore_id = ?1",
        &[json!(id)],
    )
    .await?;
    let labels_json: Vec<Value> = labels
        .iter()
        .map(|l| {
            json!({
                "id": db::i64_of(l, "id"),
                "name": db::str_of(l, "name"),
                "color": db::str_of(l, "color"),
                "isShared": db::bool_of(l, "is_shared"),
                "created_by": db::i64_of(l, "created_by"),
            })
        })
        .collect();
    let assignees_json: Vec<Value> = assignees
        .iter()
        .map(|a| json!({ "userId": db::i64_of(a, "user_id") }))
        .collect();

    let mut obj = json!({
        "id": id,
        "name": db::str_of(row, "name"),
        "frequencyType": db::str_of(row, "frequency_type"),
        "frequency": db::i64_of(row, "frequency"),
        "frequencyMetadata": parse_json_field(row, "frequency_meta_v2"),
        "nextDueDate": row.get("next_due_date").cloned().unwrap_or(Value::Null),
        "isRolling": db::bool_of(row, "is_rolling"),
        "assignedTo": row.get("assigned_to").cloned().unwrap_or(Value::Null),
        "assignees": assignees_json,
        "assignStrategy": db::str_of(row, "assign_strategy"),
        "assignmentRotation": parse_json_field(row, "assignment_rotation"),
        "isActive": db::bool_of(row, "is_active"),
        "notification": db::bool_of(row, "notification"),
        "notificationMetadata": parse_json_field(row, "notification_meta_v2"),
        "labelsV2": labels_json,
        "circleId": db::i64_of(row, "circle_id"),
        "createdAt": db::str_of(row, "created_at"),
        "updatedAt": db::str_of(row, "updated_at"),
        "createdBy": db::i64_of(row, "created_by"),
        "updatedBy": db::i64_of(row, "updated_by"),
        "status": db::i64_of(row, "status"),
        "priority": db::i64_of(row, "priority"),
        "completionWindow": row.get("completion_window").cloned().unwrap_or(Value::Null),
        "points": row.get("points").cloned().unwrap_or(Value::Null),
        "description": row.get("description").cloned().unwrap_or(Value::Null),
        "requireApproval": db::bool_of(row, "require_approval"),
        "isPrivate": db::bool_of(row, "is_private"),
        "projectId": row.get("project_id").cloned().unwrap_or(Value::Null),
        "sectionId": row.get("section_id").cloned().unwrap_or(Value::Null),
        "boardPosition": db::i64_of(row, "board_position"),
        "syncVersion": db::i64_of(row, "sync_version"),
        "completionActions": parse_json_field(row, "completion_actions"),
        "startDate": row.get("start_date").cloned().unwrap_or(Value::Null),
        "deadline": row.get("deadline").cloned().unwrap_or(Value::Null),
        "durationMinutes": row.get("duration_minutes").cloned().unwrap_or(Value::Null),
        "isInbox": db::bool_of(row, "is_inbox"),
        "sortOrder": db::i64_of(row, "sort_order"),
        "completedAt": row.get("completed_at").cloned().unwrap_or(Value::Null),
    });

    if include_subtasks {
        let subtasks = query(
            db,
            "SELECT * FROM sub_tasks WHERE chore_id = ?1 ORDER BY order_id, id",
            &[json!(id)],
        )
        .await?;
        obj["subTasks"] = Value::Array(
            subtasks
                .iter()
                .map(|s| {
                    json!({
                        "id": db::i64_of(s, "id"),
                        "orderId": db::i64_of(s, "order_id"),
                        "name": db::str_of(s, "name"),
                        "completedAt": s.get("completed_at").cloned().unwrap_or(Value::Null),
                        "completedBy": db::i64_of(s, "completed_by"),
                        "parentId": s.get("parent_id").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect(),
        );
    }

    // Thing trigger relation (at most one per chore).
    if let Some(tc) = first(db, "SELECT * FROM thing_chores WHERE chore_id = ?1 LIMIT 1", &[json!(id)]).await? {
        obj["thingChore"] = json!({
            "thingId": db::i64_of(&tc, "thing_id"),
            "choreId": id,
            "triggerState": db::str_of(&tc, "trigger_state"),
            "condition": db::str_of(&tc, "condition"),
        });
    }
    Ok(obj)
}

pub async fn get_chores(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let include_archived = query_param(&req, "includeArchived").as_deref() == Some("true");
    let include_subtasks = query_param(&req, "includeSubtasks").as_deref() == Some("true");
    let sql = if include_archived {
        "SELECT * FROM chores WHERE circle_id = ?1 ORDER BY id"
    } else {
        "SELECT * FROM chores WHERE circle_id = ?1 AND is_active = 1 ORDER BY id"
    };
    let rows = query(&db, sql, &[json!(user.circle_id)]).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        if !can_view_chore(&db, row, &user).await? {
            continue;
        }
        out.push(chore_json(&db, row, include_subtasks).await?);
    }
    res_json(Value::Array(out))
}

pub async fn can_view_chore(db: &D1Database, chore: &Value, user: &crate::auth::CurrentUser) -> ApiResult<bool> {
    let is_private = db::bool_of(chore, "is_private");
    if !is_private {
        return Ok(true);
    }
    if db::i64_of(chore, "created_by") == user.id {
        return Ok(true);
    }
    if let Some(a) = db::opt_i64(chore, "assigned_to") {
        if a == user.id {
            return Ok(true);
        }
    }
    let id = db::i64_of(chore, "id");
    let assignee = first(
        db,
        "SELECT 1 AS x FROM chore_assignees WHERE chore_id = ?1 AND user_id = ?2 LIMIT 1",
        &[json!(id), json!(user.id)],
    )
    .await?;
    Ok(assignee.is_some())
}

pub async fn get_archived(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let rows = query(
        &db,
        "SELECT * FROM chores WHERE circle_id = ?1 AND is_active = 0 ORDER BY id",
        &[json!(user.circle_id)],
    )
    .await?;
    let mut out = Vec::new();
    for row in &rows {
        if can_view_chore(&db, row, &user).await? {
            out.push(chore_json(&db, row, false).await?);
        }
    }
    res_json(Value::Array(out))
}

pub async fn get_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    let row = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    if !can_view_chore(&db, &row, &user).await? {
        return Err(ApiError::forbidden("You do not have permission to view this chore"));
    }
    res_json(chore_json(&db, &row, true).await?)
}

pub async fn get_chore_details(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    get_chore(req, env, id).await
}

pub async fn insert_chore_from_body(
    db: &D1Database,
    user: &crate::auth::CurrentUser,
    body: &Value,
    insert: bool,
) -> ApiResult<i64> {
    let now = now_iso();
    let name = str_field(body, "name").unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("Invalid request: name is required"));
    }
    let frequency_type = str_field(body, "frequencyType").unwrap_or_default();
    if !VALID_FREQUENCY_TYPES.contains(&frequency_type.as_str()) {
        return Err(ApiError::bad_request("Invalid request: invalid frequencyType"));
    }
    let strategy = str_field(body, "assignStrategy").unwrap_or_else(|| "no_assignee".into());
    if !VALID_STRATEGIES.contains(&strategy.as_str()) {
        return Err(ApiError::bad_request("Invalid request: invalid assignStrategy"));
    }

    let frequency = i64_field(body, "frequency").unwrap_or(1);
    let meta = body.get("frequencyMetadata").cloned().unwrap_or(Value::Null);
    let next_due = str_field(body, "nextDueDate");
    if next_due.is_some() {
        if let Some(d) = next_due.as_deref() {
            if db::parse_iso(d).is_none() {
                return Err(ApiError::bad_request("Invalid request: invalid nextDueDate"));
            }
        }
    }
    let is_rolling = bool_field(body, "isRolling").unwrap_or(false);
    let assigned_to = i64_field(body, "assignedTo");
    let is_active = bool_field(body, "isActive").unwrap_or(true);
    let notification = bool_field(body, "notification").unwrap_or(false);
    let notif_meta = body.get("notificationMetadata").cloned().unwrap_or(Value::Null);
    let priority = i64_field(body, "priority").unwrap_or(0);
    let completion_window = i64_field(body, "completionWindow");
    let points = i64_field(body, "points");
    let description = str_field(body, "description");
    let require_approval = bool_field(body, "requireApproval").unwrap_or(false);
    let is_private = bool_field(body, "isPrivate").unwrap_or(false);
    let project_id = i64_field(body, "projectId");
    let section_id = i64_field(body, "sectionId");
    let completion_actions = body.get("completionActions").cloned().unwrap_or_else(|| json!([]));
    let rotation = body.get("assignmentRotation").cloned().unwrap_or(Value::Null);
    let start_date = str_field(body, "startDate");
    let deadline = str_field(body, "deadline");
    let duration_minutes = i64_field(body, "durationMinutes").or_else(|| i64_field(body, "duration"));
    let is_inbox = bool_field(body, "isInbox").unwrap_or(false);
    let sort_order = i64_field(body, "sortOrder").unwrap_or(0);
    let completed_at = str_field(body, "completedAt");

    let chore_id = if insert {
        let inserted = execute(
            db,
            "INSERT INTO chores (completion_actions, name, frequency_type, frequency, frequency_meta_v2, next_due_date, is_rolling, assigned_to, assign_strategy, assignment_rotation, is_active, notification, notification_meta_v2, circle_id, created_at, updated_at, created_by, updated_by, status, priority, completion_window, points, description, require_approval, is_private, project_id, section_id, board_position, sync_version, start_date, deadline, duration_minutes, is_inbox, sort_order, completed_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,0,?19,?20,?21,?22,?23,?24,?25,?26,0,1,?27,?28,?29,?30,?31,?32)",
            &[
                json!(completion_actions.to_string()),
                json!(name),
                json!(frequency_type),
                json!(frequency),
                if meta.is_null() { Value::Null } else { json!(meta.to_string()) },
                json!(next_due),
                db::int_bool(is_rolling),
                json!(assigned_to),
                json!(strategy),
                if rotation.is_null() { Value::Null } else { json!(rotation.to_string()) },
                db::int_bool(is_active),
                db::int_bool(notification),
                if notif_meta.is_null() { Value::Null } else { json!(notif_meta.to_string()) },
                json!(user.circle_id),
                json!(now),
                json!(now),
                json!(user.id),
                json!(user.id),
                json!(priority),
                json!(completion_window),
                json!(points),
                json!(description),
                db::int_bool(require_approval),
                db::int_bool(is_private),
                json!(project_id),
                json!(section_id),
                json!(start_date),
                json!(deadline),
                json!(duration_minutes),
                db::int_bool(is_inbox),
                json!(sort_order),
                json!(completed_at),
            ],
        )
        .await?;
        inserted.last_row_id
    } else {
        let chore_id = i64_field(body, "id").ok_or_else(|| ApiError::bad_request("Invalid request: id is required"))?;
        // Preserve extra Todoist fields when an update body omits them.
        let existing = load_chore_row(db, chore_id, user.circle_id).await?;
        let prev_start = existing.as_ref().and_then(|r| r.get("start_date").cloned()).unwrap_or(Value::Null);
        let prev_deadline = existing.as_ref().and_then(|r| r.get("deadline").cloned()).unwrap_or(Value::Null);
        let prev_duration = existing.as_ref().and_then(|r| r.get("duration_minutes").cloned()).unwrap_or(Value::Null);
        let prev_inbox = existing.as_ref().map(|r| db::i64_of(r, "is_inbox")).unwrap_or(0);
        let prev_sort = existing.as_ref().map(|r| db::i64_of(r, "sort_order")).unwrap_or(0);
        let prev_completed = existing.as_ref().and_then(|r| r.get("completed_at").cloned()).unwrap_or(Value::Null);
        let final_start = if body.get("startDate").is_some() { json!(start_date) } else { prev_start };
        let final_deadline = if body.get("deadline").is_some() { json!(deadline) } else { prev_deadline };
        let final_duration = if body.get("durationMinutes").is_some() || body.get("duration").is_some() { json!(duration_minutes) } else { prev_duration };
        let final_inbox = if body.get("isInbox").is_some() { if is_inbox { 1 } else { 0 } } else { prev_inbox };
        let final_sort = if body.get("sortOrder").is_some() { sort_order } else { prev_sort };
        let final_completed = if body.get("completedAt").is_some() { json!(completed_at) } else { prev_completed };
        let res = execute(
            db,
            "UPDATE chores SET completion_actions = ?1, name = ?2, frequency_type = ?3, frequency = ?4, frequency_meta_v2 = ?5, next_due_date = ?6, is_rolling = ?7, assigned_to = ?8, assign_strategy = ?9, assignment_rotation = ?10, is_active = ?11, notification = ?12, notification_meta_v2 = ?13, priority = ?14, completion_window = ?15, points = ?16, description = ?17, require_approval = ?18, is_private = ?19, project_id = ?20, section_id = ?21, updated_at = ?22, updated_by = ?23, start_date = ?24, deadline = ?25, duration_minutes = ?26, is_inbox = ?27, sort_order = ?28, completed_at = ?29, sync_version = sync_version + 1 WHERE id = ?30 AND circle_id = ?31",
            &[
                json!(completion_actions.to_string()),
                json!(name),
                json!(frequency_type),
                json!(frequency),
                if meta.is_null() { Value::Null } else { json!(meta.to_string()) },
                json!(next_due),
                db::int_bool(is_rolling),
                json!(assigned_to),
                json!(strategy),
                if rotation.is_null() { Value::Null } else { json!(rotation.to_string()) },
                db::int_bool(is_active),
                db::int_bool(notification),
                if notif_meta.is_null() { Value::Null } else { json!(notif_meta.to_string()) },
                json!(priority),
                json!(completion_window),
                json!(points),
                json!(description),
                db::int_bool(require_approval),
                db::int_bool(is_private),
                json!(project_id),
                json!(section_id),
                json!(now),
                json!(user.id),
                final_start,
                final_deadline,
                final_duration,
                json!(final_inbox),
                json!(final_sort),
                final_completed,
                json!(chore_id),
                json!(user.circle_id),
            ],
        )
        .await?;
        if res.changes == 0 {
            return Err(ApiError::not_found("Chore not found"));
        }
        chore_id
    };

    // Assignees
    if let Some(arr) = body.get("assignees").and_then(|v| v.as_array()) {
        execute(db, "DELETE FROM chore_assignees WHERE chore_id = ?1", &[json!(chore_id)]).await?;
        for a in arr {
            let uid = a
                .get("userId")
                .or_else(|| a.get("user_id"))
                .and_then(|v| v.as_i64())
                .or_else(|| a.as_i64());
            if let Some(uid) = uid {
                execute(
                    db,
                    "INSERT OR IGNORE INTO chore_assignees (chore_id, user_id) VALUES (?1, ?2)",
                    &[json!(chore_id), json!(uid)],
                )
                .await?;
            }
        }
    }

    // Labels
    if let Some(arr) = body.get("labelsV2").and_then(|v| v.as_array()) {
        execute(db, "DELETE FROM chore_labels WHERE chore_id = ?1", &[json!(chore_id)]).await?;
        for l in arr {
            let lid = l.get("id").and_then(|v| v.as_i64()).or_else(|| l.as_i64());
            if let Some(lid) = lid {
                let belongs = first(
                    db,
                    "SELECT id FROM labels WHERE id = ?1 AND (circle_id = ?2 OR (is_shared = 1 AND circle_id = ?2))",
                    &[json!(lid), json!(user.circle_id)],
                )
                .await?;
                if belongs.is_some() {
                    execute(
                        db,
                        "INSERT OR IGNORE INTO chore_labels (chore_id, label_id, user_id) VALUES (?1, ?2, ?3)",
                        &[json!(chore_id), json!(lid), json!(user.id)],
                    )
                    .await?;
                }
            }
        }
    }

    // Subtasks: replace when provided.
    if let Some(arr) = body.get("subTasks").and_then(|v| v.as_array()) {
        execute(db, "DELETE FROM sub_tasks WHERE chore_id = ?1", &[json!(chore_id)]).await?;
        for (idx, s) in arr.iter().enumerate() {
            let sname = str_field(s, "name").unwrap_or_default();
            if sname.is_empty() {
                continue;
            }
            execute(
                db,
                "INSERT INTO sub_tasks (chore_id, order_id, name, completed_at, completed_by, parent_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                &[
                    json!(chore_id),
                    json!(i64_field(s, "orderId").unwrap_or(idx as i64)),
                    json!(sname),
                    json!(str_field(s, "completedAt")),
                    json!(i64_field(s, "completedBy").unwrap_or(0)),
                    json!(i64_field(s, "parentId")),
                ],
            )
            .await?;
        }
    }

    // Thing trigger
    if let Some(tt) = body.get("thingTrigger").filter(|v| !v.is_null()) {
        let thing_id = tt.get("thingID").or_else(|| tt.get("thingId")).and_then(|v| v.as_i64());
        let trigger_state = tt
            .get("triggerState")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        if let Some(thing_id) = thing_id {
            let condition = str_field(tt, "condition").unwrap_or_default();
            execute(
                db,
                "INSERT OR REPLACE INTO thing_chores (thing_id, chore_id, trigger_state, condition) VALUES (?1, ?2, ?3, ?4)",
                &[json!(thing_id), json!(chore_id), json!(trigger_state), json!(condition)],
            )
            .await?;
        }
    }

    // Record sync tombstone bump: updating chores bumps sync_version already.
    Ok(chore_id)
}

pub async fn create_chore(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    let id = insert_chore_from_body(&db, &user, &body, true).await?;
    let _ = crate::routes::extras::emit_webhook(
        &db,
        &env,
        user.circle_id,
        "chore.created",
        json!({ "choreId": id, "name": str_field(&body, "name"), "createdBy": user.id }),
    )
    .await;
    ok_json(json!({ "res": id }))
}

pub async fn bulk_create_chores(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    let arr = body
        .as_array()
        .or_else(|| body.get("chores").and_then(|v| v.as_array()))
        .cloned()
        .unwrap_or_default();
    let mut ids = Vec::new();
    for item in &arr {
        ids.push(insert_chore_from_body(&db, &user, item, true).await?);
    }
    ok_json(json!({ "res": ids }))
}

pub async fn edit_chore(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let body = body_json(&mut req).await?;
    insert_chore_from_body(&db, &user, &body, false).await?;
    ok_json(json!({ "message": "Chore updated successfully" }))
}

pub async fn delete_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:delete").await?;
    let chore_id = parse_id(id)?;
    let row = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    if !user.is_admin_or_manager() && db::i64_of(&row, "created_by") != user.id {
        return Err(ApiError::forbidden("You do not have permission to delete this chore"));
    }
    execute(&db, "DELETE FROM chore_assignees WHERE chore_id = ?1", &[json!(chore_id)]).await?;
    execute(&db, "DELETE FROM chore_labels WHERE chore_id = ?1", &[json!(chore_id)]).await?;
    execute(&db, "DELETE FROM sub_tasks WHERE chore_id = ?1", &[json!(chore_id)]).await?;
    execute(&db, "DELETE FROM chore_histories WHERE chore_id = ?1", &[json!(chore_id)]).await?;
    execute(&db, "DELETE FROM thing_chores WHERE chore_id = ?1", &[json!(chore_id)]).await?;
    execute(&db, "DELETE FROM chores WHERE id = ?1", &[json!(chore_id)]).await?;
    let sync_version = db::i64_of(&row, "sync_version") + 1;
    execute(
        &db,
        "INSERT INTO tombstones (circle_id, entity_type, entity_id, sync_version) VALUES (?1, 1, ?2, ?3)",
        &[json!(user.circle_id), json!(chore_id), json!(sync_version)],
    )
    .await?;
    ok_json(json!({ "message": "Chore deleted successfully", "syncVersion": sync_version }))
}

fn parse_meta(row: &Value) -> Option<FrequencyMetadata> {
    row.get("frequency_meta_v2")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<FrequencyMetadata>(s).ok())
}

fn parse_dt(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(|x| x.as_str()).and_then(db::parse_iso)
}

async fn apply_completion(
    db: &D1Database,
    user: &crate::auth::CurrentUser,
    chore: &Value,
    status: i64,
    performed: DateTime<Utc>,
    note: Option<String>,
) -> ApiResult<Value> {
    let chore_id = db::i64_of(chore, "id");
    let now = performed.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let due_date = chore.get("next_due_date").cloned().unwrap_or(Value::Null);
    let points = db::opt_i64(chore, "points");
    let freq_type = db::str_of(chore, "frequency_type").to_string();
    let frequency = db::i64_of(chore, "frequency");
    let meta = parse_meta(chore);
    let mut next_due = recurrence::next_due_date(
        &freq_type,
        frequency,
        meta.as_ref(),
        parse_dt(chore.get("next_due_date")),
        db::bool_of(chore, "is_rolling"),
        performed,
    );
    // Apply per-occurrence exceptions (skip or move) for the computed next date.
    for _ in 0..10 {
        let Some(nd) = next_due else { break };
        let nd_iso = nd.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let nd_day = nd.format("%Y-%m-%d").to_string();
        let ex = first(
            db,
            "SELECT * FROM recurrence_exceptions WHERE chore_id = ?1 AND (occurrence_date = ?2 OR substr(occurrence_date, 1, 10) = ?3) LIMIT 1",
            &[json!(chore_id), json!(nd_iso), json!(nd_day)],
        )
        .await?;
        match ex {
            Some(e) if db::str_of(&e, "action") == "move" => {
                if let Some(new_d) = db::opt_str(&e, "new_date").and_then(|s| db::parse_iso(&s)) {
                    next_due = Some(new_d);
                }
                break;
            }
            Some(_) => {
                next_due = recurrence::next_due_date(
                    &freq_type,
                    frequency,
                    meta.as_ref(),
                    Some(nd),
                    db::bool_of(chore, "is_rolling"),
                    nd + chrono::Duration::seconds(1),
                );
            }
            None => break,
        }
    }
    let next_due_str = next_due.map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    let sync_version = db::i64_of(chore, "sync_version") + 1;

    execute(
        db,
        "INSERT INTO chore_histories (chore_id, performed_at, completed_by, assigned_to, notes, due_date, updated_at, created_at, status, points, sync_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10)",
        &[
            json!(chore_id),
            json!(now),
            json!(user.id),
            json!(chore.get("assigned_to").cloned().unwrap_or(Value::Null)),
            json!(note),
            json!(due_date),
            json!(now),
            json!(status),
            json!(points),
            json!(sync_version),
        ],
    )
    .await?;

    if let Some(nd) = &next_due_str {
        execute(
            db,
            "UPDATE chores SET next_due_date = ?1, status = 0, updated_at = ?2, updated_by = ?3, sync_version = ?4 WHERE id = ?5",
            &[json!(nd), json!(now), json!(user.id), json!(sync_version), json!(chore_id)],
        )
        .await?;
    } else {
        execute(
            db,
            "UPDATE chores SET is_active = 0, status = 0, completed_at = ?1, updated_at = ?1, updated_by = ?2, sync_version = ?3 WHERE id = ?4",
            &[json!(now), json!(user.id), json!(sync_version), json!(chore_id)],
        )
        .await?;
    }

    if status == 1 && freq_type != "once" {
        execute(
            db,
            "UPDATE sub_tasks SET completed_at = NULL, completed_by = 0 WHERE chore_id = ?1",
            &[json!(chore_id)],
        )
        .await?;
        if let Some(pts) = points {
            if pts != 0 {
                circles::add_points(db, user.id, user.circle_id, pts, user.id).await?;
            }
        }
    }
    // Completion actions: update referenced things when defined.
    if status == 1 {
        if let Some(actions) = chore
            .get("completion_actions")
            .and_then(|v| v.as_str())
            .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        {
            for a in actions {
                let thing_id = a.get("thingId").and_then(|v| v.as_i64());
                let value = a.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let op = a.get("operation").and_then(|v| v.as_str()).unwrap_or("set");
                if let Some(tid) = thing_id {
                    if op == "set" {
                        let _ = execute(
                            db,
                            "UPDATE things SET state = ?1, updated_at = ?2 WHERE id = ?3 AND circle_id = ?4",
                            &[json!(value), json!(now), json!(tid), json!(user.circle_id)],
                        )
                        .await;
                    }
                }
            }
        }
    }

    let updated = load_chore_row(db, chore_id, user.circle_id).await?.unwrap_or_else(|| chore.clone());
    chore_json(db, &updated, true).await
}

pub async fn complete_chore(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:execute").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let chore = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    if !can_view_chore(&db, &chore, &user).await? {
        return Err(ApiError::forbidden("You do not have permission to complete this chore"));
    }
    let strategy = db::str_of(&chore, "assign_strategy");
    let assigned = db::opt_i64(&chore, "assigned_to");
    let is_assignee = assigned == Some(user.id) || assigned.is_none()
        || first(&db, "SELECT 1 AS x FROM chore_assignees WHERE chore_id = ?1 AND user_id = ?2", &[json!(chore_id), json!(user.id)]).await?.is_some();
    if strategy != "no_assignee" && !is_assignee && !user.is_admin_or_manager() {
        return Err(ApiError::bad_request("User is not assigned to chore"));
    }
    let performed = body
        .get("completedDate")
        .and_then(|v| v.as_str())
        .and_then(db::parse_iso)
        .unwrap_or_else(Utc::now);
    let note = str_field(&body, "note").or_else(|| str_field(&body, "notes"));

    if db::bool_of(&chore, "require_approval") && !user.is_admin_or_manager() {
        let updated = apply_completion(&db, &user, &chore, 3, performed, note).await?;
        execute(
            &db,
            "UPDATE chores SET status = 3 WHERE id = ?1",
            &[json!(chore_id)],
        )
        .await?;
        return ok_json(json!({ "res": updated, "message": "Chore completion submitted for approval" }));
    }
    let updated = apply_completion(&db, &user, &chore, 1, performed, note).await?;
    let _ = crate::routes::extras::emit_webhook(
        &db,
        &env,
        user.circle_id,
        "chore.completed",
        json!({
            "choreId": chore_id,
            "name": db::str_of(&chore, "name"),
            "completedBy": user.id,
        }),
    )
    .await;
    ok_json(json!({ "res": updated }))
}

pub async fn skip_chore(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:execute").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let chore = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    if !can_view_chore(&db, &chore, &user).await? {
        return Err(ApiError::forbidden("You do not have permission to skip this chore"));
    }
    let performed = body
        .get("completedDate")
        .and_then(|v| v.as_str())
        .and_then(db::parse_iso)
        .unwrap_or_else(Utc::now);
    let updated = apply_completion(&db, &user, &chore, 2, performed, None).await?;
    ok_json(json!({ "res": updated }))
}

pub async fn approve_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:approve").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("Only circle admins or managers can approve chores"));
    }
    let chore_id = parse_id(id)?;
    let chore = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let pending = first(
        &db,
        "SELECT * FROM chore_histories WHERE chore_id = ?1 AND status = 3 ORDER BY id DESC LIMIT 1",
        &[json!(chore_id)],
    )
    .await?;
    let Some(pending) = pending else {
        return Err(ApiError::bad_request("No pending completion to approve"));
    };
    execute(
        &db,
        "UPDATE chore_histories SET status = 1, updated_at = ?1 WHERE id = ?2",
        &[json!(now_iso()), json!(db::i64_of(&pending, "id"))],
    )
    .await?;
    let performer = db::i64_of(&pending, "completed_by");
    if let Some(pts) = db::opt_i64(&chore, "points") {
        if pts != 0 {
            circles::add_points(&db, performer, user.circle_id, pts, user.id).await?;
        }
    }
    execute(&db, "UPDATE chores SET status = 0, updated_at = ?1 WHERE id = ?2", &[json!(now_iso()), json!(chore_id)]).await?;
    let updated = load_chore_row(&db, chore_id, user.circle_id).await?.unwrap_or(chore);
    ok_json(json!({ "res": chore_json(&db, &updated, true).await? }))
}

pub async fn reject_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:approve").await?;
    if !user.is_admin_or_manager() {
        return Err(ApiError::forbidden("Only circle admins or managers can reject chores"));
    }
    let chore_id = parse_id(id)?;
    let chore = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let pending = first(
        &db,
        "SELECT * FROM chore_histories WHERE chore_id = ?1 AND status = 3 ORDER BY id DESC LIMIT 1",
        &[json!(chore_id)],
    )
    .await?;
    if let Some(pending) = pending {
        execute(
            &db,
            "UPDATE chore_histories SET status = 4, updated_at = ?1 WHERE id = ?2",
            &[json!(now_iso()), json!(db::i64_of(&pending, "id"))],
        )
        .await?;
    } else {
        return Err(ApiError::bad_request("No pending completion to reject"));
    }
    execute(&db, "UPDATE chores SET status = 0, updated_at = ?1 WHERE id = ?2", &[json!(now_iso()), json!(chore_id)]).await?;
    let updated = load_chore_row(&db, chore_id, user.circle_id).await?.unwrap_or(chore);
    ok_json(json!({ "res": chore_json(&db, &updated, true).await? }))
}

pub async fn undo_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:history:write").await?;
    let chore_id = parse_id(id)?;
    let chore = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let history = first(
        &db,
        "SELECT * FROM chore_histories WHERE chore_id = ?1 AND status IN (1, 2) ORDER BY id DESC LIMIT 1",
        &[json!(chore_id)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("No completion to undo"))?;
    execute(&db, "DELETE FROM chore_histories WHERE id = ?1", &[json!(db::i64_of(&history, "id"))]).await?;
    let due = history.get("due_date").cloned().unwrap_or(Value::Null);
    execute(
        &db,
        "UPDATE chores SET next_due_date = ?1, is_active = 1, status = 0, updated_at = ?2, sync_version = sync_version + 1 WHERE id = ?3",
        &[json!(due), json!(now_iso()), json!(chore_id)],
    )
    .await?;
    if db::i64_of(&history, "status") == 1 {
        if let Some(pts) = db::opt_i64(&history, "points") {
            if pts != 0 {
                circles::add_points(&db, db::i64_of(&history, "completed_by"), user.circle_id, -pts, user.id).await?;
            }
        }
    }
    let updated = load_chore_row(&db, chore_id, user.circle_id).await?.unwrap_or(chore);
    ok_json(json!({ "res": chore_json(&db, &updated, true).await? }))
}

pub async fn archive_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    execute(
        &db,
        "UPDATE chores SET is_active = 0, completed_at = COALESCE(completed_at, ?1), updated_at = ?1, updated_by = ?2, sync_version = sync_version + 1 WHERE id = ?3 AND circle_id = ?4",
        &[json!(now_iso()), json!(user.id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    ok_json(json!({ "message": "Chore archived successfully" }))
}

pub async fn unarchive_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    execute(
        &db,
        "UPDATE chores SET is_active = 1, updated_at = ?1, updated_by = ?2, sync_version = sync_version + 1 WHERE id = ?3 AND circle_id = ?4",
        &[json!(now_iso()), json!(user.id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    ok_json(json!({ "message": "Chore unarchived successfully" }))
}

pub async fn update_priority(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let priority = i64_field(&body, "priority").ok_or_else(|| ApiError::bad_request("Invalid request"))?;
    if !(0..=4).contains(&priority) {
        return Err(ApiError::bad_request("Invalid priority"));
    }
    let res = execute(
        &db,
        "UPDATE chores SET priority = ?1, updated_at = ?2, updated_by = ?3, sync_version = sync_version + 1 WHERE id = ?4 AND circle_id = ?5",
        &[json!(priority), json!(now_iso()), json!(user.id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Chore not found"));
    }
    ok_json(json!({}))
}

pub async fn update_assignee(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let assignee = i64_field(&body, "assignee");
    if let Some(a) = assignee {
        let member = first(
            &db,
            "SELECT 1 AS x FROM user_circles WHERE user_id = ?1 AND circle_id = ?2 AND is_active = 1",
            &[json!(a), json!(user.circle_id)],
        )
        .await?;
        if member.is_none() {
            return Err(ApiError::bad_request("Invalid assignee"));
        }
    }
    let res = execute(
        &db,
        "UPDATE chores SET assigned_to = ?1, updated_at = ?2, updated_by = ?3, sync_version = sync_version + 1 WHERE id = ?4 AND circle_id = ?5",
        &[json!(assignee), json!(now_iso()), json!(user.id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Chore not found"));
    }
    ok_json(json!({}))
}

pub async fn update_due_date(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let due = str_field(&body, "dueDate").or_else(|| str_field(&body, "nextDueDate"));
    if let Some(d) = due.as_deref() {
        if db::parse_iso(d).is_none() {
            return Err(ApiError::bad_request("Invalid date"));
        }
    }
    let res = execute(
        &db,
        "UPDATE chores SET next_due_date = ?1, updated_at = ?2, updated_by = ?3, sync_version = sync_version + 1 WHERE id = ?4 AND circle_id = ?5",
        &[json!(due), json!(now_iso()), json!(user.id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Chore not found"));
    }
    ok_json(json!({ "message": "Chore due date updated successfully" }))
}

pub async fn update_subtask_completed(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:execute").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await?;
    let sub_id = i64_field(&body, "id")
        .or_else(|| i64_field(&body, "subTaskId"))
        .or_else(|| i64_field(&body, "subtaskId"))
        .unwrap_or(0);
    let completed = bool_field(&body, "completed")
        .or_else(|| body.get("completedAt").map(|v| !v.is_null()))
        .unwrap_or(true);
    let sub = first(
        &db,
        "SELECT s.* FROM sub_tasks s JOIN chores c ON c.id = s.chore_id WHERE s.id = ?1 AND c.circle_id = ?2",
        &[json!(sub_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("Invalid subtask"))?;
    if db::i64_of(&sub, "chore_id") != chore_id {
        return Err(ApiError::bad_request("Invalid subtask"));
    }
    if completed {
        let at = str_field(&body, "completedAt").unwrap_or_else(now_iso);
        execute(
            &db,
            "UPDATE sub_tasks SET completed_at = ?1, completed_by = ?2 WHERE id = ?3",
            &[json!(at), json!(user.id), json!(sub_id)],
        )
        .await?;
    } else {
        execute(
            &db,
            "UPDATE sub_tasks SET completed_at = NULL, completed_by = 0 WHERE id = ?1",
            &[json!(sub_id)],
        )
        .await?;
    }
    ok_json(json!({}))
}

pub async fn get_chore_history(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let rows = query(
        &db,
        "SELECT * FROM chore_histories WHERE chore_id = ?1 ORDER BY id DESC LIMIT 100",
        &[json!(chore_id)],
    )
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|h| {
            json!({
                "id": db::i64_of(h, "id"),
                "choreId": db::i64_of(h, "chore_id"),
                "performedAt": h.get("performed_at").cloned().unwrap_or(Value::Null),
                "completedBy": db::i64_of(h, "completed_by"),
                "assignedTo": h.get("assigned_to").cloned().unwrap_or(Value::Null),
                "notes": h.get("notes").cloned().unwrap_or(Value::Null),
                "dueDate": h.get("due_date").cloned().unwrap_or(Value::Null),
                "updatedAt": h.get("updated_at").cloned().unwrap_or(Value::Null),
                "createdAt": db::str_of(h, "created_at"),
                "status": db::i64_of(h, "status"),
                "points": h.get("points").cloned().unwrap_or(Value::Null),
                "syncVersion": db::i64_of(h, "sync_version"),
            })
        })
        .collect();
    res_json(Value::Array(out))
}

pub async fn get_history(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let rows = query(
        &db,
        "SELECT h.*, c.name AS chore_name FROM chore_histories h JOIN chores c ON c.id = h.chore_id WHERE c.circle_id = ?1 ORDER BY h.id DESC LIMIT 200",
        &[json!(user.circle_id)],
    )
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|h| {
            json!({
                "id": db::i64_of(h, "id"),
                "choreId": db::i64_of(h, "chore_id"),
                "choreName": db::str_of(h, "chore_name"),
                "performedAt": h.get("performed_at").cloned().unwrap_or(Value::Null),
                "completedBy": db::i64_of(h, "completed_by"),
                "assignedTo": h.get("assigned_to").cloned().unwrap_or(Value::Null),
                "notes": h.get("notes").cloned().unwrap_or(Value::Null),
                "dueDate": h.get("due_date").cloned().unwrap_or(Value::Null),
                "createdAt": db::str_of(h, "created_at"),
                "status": db::i64_of(h, "status"),
                "points": h.get("points").cloned().unwrap_or(Value::Null),
                "syncVersion": db::i64_of(h, "sync_version"),
            })
        })
        .collect();
    res_json(Value::Array(out))
}

pub async fn modify_history(mut req: Request, env: Env, id: &str, history_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:history:write").await?;
    let chore_id = parse_id(id)?;
    let hid = parse_id(history_id)?;
    let body = body_json(&mut req).await?;
    let note = str_field(&body, "note").or_else(|| str_field(&body, "notes"));
    let performed = str_field(&body, "performedAt");
    let res = execute(
        &db,
        "UPDATE chore_histories SET notes = COALESCE(?1, notes), performed_at = COALESCE(?2, performed_at), updated_at = ?3 WHERE id = ?4 AND chore_id = ?5 AND chore_id IN (SELECT id FROM chores WHERE circle_id = ?6)",
        &[json!(note), json!(performed), json!(now_iso()), json!(hid), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("History entry not found"));
    }
    ok_json(json!({}))
}

pub async fn delete_history(req: Request, env: Env, id: &str, history_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:history:write").await?;
    let chore_id = parse_id(id)?;
    let hid = parse_id(history_id)?;
    let res = execute(
        &db,
        "DELETE FROM chore_histories WHERE id = ?1 AND chore_id = ?2 AND chore_id IN (SELECT id FROM chores WHERE circle_id = ?3)",
        &[json!(hid), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("History entry not found"));
    }
    ok_json(json!({}))
}

// ── Time tracking ───────────────────────────────────────────────────────────

fn session_json(s: &Value) -> Value {
    let pause_log: Value = s
        .get("pause_log")
        .and_then(|v| v.as_str())
        .and_then(|x| serde_json::from_str(x).ok())
        .unwrap_or_else(|| json!([]));
    json!({
        "id": db::i64_of(s, "id"),
        "choreId": db::i64_of(s, "chore_id"),
        "choreHistoryId": db::i64_of(s, "chore_history_id"),
        "startTime": db::str_of(s, "start_time"),
        "endTime": s.get("end_time").cloned().unwrap_or(Value::Null),
        "duration": db::i64_of(s, "duration"),
        "status": db::i64_of(s, "status"),
        "pauseLog": pause_log,
        "updatedBy": db::i64_of(s, "updated_by"),
        "updatedAt": db::str_of(s, "updated_at"),
    })
}

pub async fn get_timer(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let rows = query(&db, "SELECT * FROM time_sessions WHERE chore_id = ?1 ORDER BY id DESC", &[json!(chore_id)]).await?;
    res_json(Value::Array(rows.iter().map(session_json).collect()))
}

pub async fn start_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:execute").await?;
    let chore_id = parse_id(id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let active = first(
        &db,
        "SELECT * FROM time_sessions WHERE chore_id = ?1 AND status = 0 ORDER BY id DESC LIMIT 1",
        &[json!(chore_id)],
    )
    .await?;
    if active.is_some() {
        let rows = query(&db, "SELECT * FROM time_sessions WHERE chore_id = ?1 ORDER BY id DESC", &[json!(chore_id)]).await?;
        return res_json(json!(rows.iter().map(session_json).collect::<Vec<_>>()));
    }
    let now = now_iso();
    let pause_log = json!([{ "start": now, "end": Value::Null, "duration": 0, "updatedBy": user.id }]);
    let inserted = execute(
        &db,
        "INSERT INTO time_sessions (chore_id, chore_history_id, start_time, duration, status, pause_log, updated_by, updated_at) VALUES (?1, 0, ?2, 0, 0, ?3, ?4, ?2)",
        &[json!(chore_id), json!(now), json!(pause_log.to_string()), json!(user.id)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM time_sessions WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    res_json(row.as_ref().map(session_json).unwrap_or(Value::Null))
}

pub async fn pause_chore(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:execute").await?;
    let chore_id = parse_id(id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let session = first(
        &db,
        "SELECT * FROM time_sessions WHERE chore_id = ?1 AND status = 0 ORDER BY id DESC LIMIT 1",
        &[json!(chore_id)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("No active timer"))?;
    let now = Utc::now();
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut pause_log: Vec<Value> = session
        .get("pause_log")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let mut duration = db::i64_of(&session, "duration");
    if let Some(last) = pause_log.last_mut() {
        let start = last.get("start").and_then(|v| v.as_str()).and_then(db::parse_iso);
        last["end"] = json!(now_s);
        if let Some(st) = start {
            let d = (now - st).num_seconds().max(0);
            last["duration"] = json!(d);
            duration += d;
            last["updatedBy"] = json!(user.id);
        }
    }
    execute(
        &db,
        "UPDATE time_sessions SET pause_log = ?1, duration = ?2, updated_by = ?3, updated_at = ?4 WHERE id = ?5",
        &[
            json!(serde_json::to_string(&pause_log)?),
            json!(duration),
            json!(user.id),
            json!(now_s),
            json!(db::i64_of(&session, "id")),
        ],
    )
    .await?;
    ok_json(json!({ "message": "Timer paused" }))
}

pub async fn reset_timer(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:execute").await?;
    let chore_id = parse_id(id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    execute(&db, "DELETE FROM time_sessions WHERE chore_id = ?1", &[json!(chore_id)]).await?;
    ok_json(json!({}))
}

pub async fn update_time_session(mut req: Request, env: Env, id: &str, session_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:history:write").await?;
    let chore_id = parse_id(id)?;
    let sid = parse_id(session_id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let body = body_json(&mut req).await?;
    let duration = i64_field(&body, "duration");
    let end_time = str_field(&body, "endTime");
    let res = execute(
        &db,
        "UPDATE time_sessions SET duration = COALESCE(?1, duration), end_time = COALESCE(?2, end_time), updated_by = ?3, updated_at = ?4 WHERE id = ?5 AND chore_id = ?6",
        &[json!(duration), json!(end_time), json!(user.id), json!(now_iso()), json!(sid), json!(chore_id)],
    )
    .await?;
    if res.changes == 0 {
        return Err(ApiError::not_found("Time session not found"));
    }
    ok_json(json!({}))
}

pub async fn delete_time_session(req: Request, env: Env, id: &str, session_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:history:write").await?;
    let chore_id = parse_id(id)?;
    let sid = parse_id(session_id)?;
    if load_chore_row(&db, chore_id, user.circle_id).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    execute(
        &db,
        "DELETE FROM time_sessions WHERE id = ?1 AND chore_id = ?2",
        &[json!(sid), json!(chore_id)],
    )
    .await?;
    ok_json(json!({}))
}

pub async fn send_nudge(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    let body = body_json(&mut req).await.unwrap_or(Value::Null);
    let chore = load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let message = str_field(&body, "message")
        .unwrap_or_else(|| format!("You have been nudged to complete '{}'", db::str_of(&chore, "name")));
    let target = db::opt_i64(&chore, "assigned_to").unwrap_or(0);
    if target == user.id || target == 0 {
        return Err(ApiError::bad_request("Cannot nudge yourself or no valid targets found"));
    }
    execute(
        &db,
        "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at) VALUES (?1, ?2, ?3, '', ?4, 0, 5, ?5, ?5)",
        &[json!(chore_id), json!(user.circle_id), json!(target), json!(message), json!(now_iso())],
    )
    .await?;
    ok_json(json!({ "message": "Nudge sent successfully" }))
}
