use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{body_json, ok_json};
use serde_json::{json, Value};
use worker::*;

const PROTOCOL_VERSION: &str = "2025-03-26";

fn tool_defs() -> Value {
    json!([
        {
            "name": "list_chores",
            "description": "List all active chores in the current circle",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "get_chore",
            "description": "Get a single chore by id",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "number" } },
                "required": ["id"]
            }
        },
        {
            "name": "create_chore",
            "description": "Create a chore. frequencyType is one of once, daily, weekly, monthly, yearly, adaptive, interval, days_of_the_week, day_of_the_month.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "frequencyType": { "type": "string" },
                    "frequency": { "type": "number" },
                    "nextDueDate": { "type": "string" },
                    "assignedTo": { "type": "number" },
                    "points": { "type": "number" },
                    "description": { "type": "string" },
                    "priority": { "type": "number" }
                },
                "required": ["name", "frequencyType"]
            }
        },
        {
            "name": "complete_chore",
            "description": "Mark a chore as completed",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "number" },
                    "note": { "type": "string" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "delete_chore",
            "description": "Delete a chore by id",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "number" } },
                "required": ["id"]
            }
        },
        {
            "name": "list_things",
            "description": "List all things in the current circle",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "update_thing_state",
            "description": "Update the state of a thing",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "number" },
                    "state": { "type": "string" }
                },
                "required": ["id", "state"]
            }
        }
    ])
}

fn tool_result(value: Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": value.to_string() }],
        "isError": is_error,
    })
}

async fn call_tool(db: &D1Database, user: &crate::auth::CurrentUser, name: &str, args: &Value) -> ApiResult<Value> {
    let id = args.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    match name {
        "list_chores" => {
            let rows = query(
                db,
                "SELECT * FROM chores WHERE circle_id = ?1 AND is_active = 1 ORDER BY id",
                &[json!(user.circle_id)],
            )
            .await?;
            let mut out = Vec::new();
            for r in &rows {
                if crate::routes::chores::can_view_chore(db, r, user).await? {
                    out.push(crate::routes::chores::chore_json(db, r, false).await?);
                }
            }
            Ok(tool_result(Value::Array(out), false))
        }
        "get_chore" => {
            let row = first(
                db,
                "SELECT * FROM chores WHERE id = ?1 AND circle_id = ?2",
                &[json!(id), json!(user.circle_id)],
            )
            .await?
            .ok_or_else(|| ApiError::not_found("Chore not found"))?;
            let chore = crate::routes::chores::chore_json(db, &row, true).await?;
            Ok(tool_result(chore, false))
        }
        "create_chore" => {
            let name_s = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let freq = args.get("frequencyType").and_then(|v| v.as_str()).unwrap_or("once");
            if name_s.is_empty() {
                return Ok(tool_result(json!({ "error": "name is required" }), true));
            }
            let now = now_iso();
            let inserted = execute(
                db,
                "INSERT INTO chores (completion_actions, name, frequency_type, frequency, next_due_date, assign_strategy, is_active, circle_id, created_at, updated_at, created_by, updated_by, status, priority, points, description, require_approval, is_private, board_position, sync_version) VALUES ('[]', ?1, ?2, ?3, ?4, 'no_assignee', 1, ?5, ?6, ?6, ?7, ?7, 0, ?8, ?9, ?10, 0, 0, 0, 1)",
                &[
                    json!(name_s),
                    json!(freq),
                    json!(args.get("frequency").and_then(|v| v.as_i64()).unwrap_or(1)),
                    json!(args.get("nextDueDate").and_then(|v| v.as_str())),
                    json!(user.circle_id),
                    json!(now),
                    json!(user.id),
                    json!(args.get("priority").and_then(|v| v.as_i64()).unwrap_or(0)),
                    json!(args.get("points").and_then(|v| v.as_i64())),
                    json!(args.get("description").and_then(|v| v.as_str())),
                ],
            )
            .await?;
            if let Some(assignee) = args.get("assignedTo").and_then(|v| v.as_i64()) {
                let _ = execute(
                    db,
                    "UPDATE chores SET assigned_to = ?1 WHERE id = ?2",
                    &[json!(assignee), json!(inserted.last_row_id)],
                )
                .await;
            }
            Ok(tool_result(json!({ "id": inserted.last_row_id, "message": "Chore created" }), false))
        }
        "complete_chore" => {
            let row = first(
                db,
                "SELECT * FROM chores WHERE id = ?1 AND circle_id = ?2",
                &[json!(id), json!(user.circle_id)],
            )
            .await?
            .ok_or_else(|| ApiError::not_found("Chore not found"))?;
            let now = now_iso();
            let sync_version = db::i64_of(&row, "sync_version") + 1;
            let points = db::opt_i64(&row, "points");
            execute(
                db,
                "INSERT INTO chore_histories (chore_id, performed_at, completed_by, assigned_to, notes, due_date, updated_at, created_at, status, points, sync_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?2, ?2, 1, ?7, ?8)",
                &[
                    json!(id),
                    json!(now),
                    json!(user.id),
                    json!(row.get("assigned_to").cloned().unwrap_or(Value::Null)),
                    json!(args.get("note").and_then(|v| v.as_str())),
                    json!(row.get("next_due_date").cloned().unwrap_or(Value::Null)),
                    json!(points),
                    json!(sync_version),
                ],
            )
            .await?;
            execute(
                db,
                "UPDATE chores SET is_active = 0, updated_at = ?1, updated_by = ?2, sync_version = ?3 WHERE id = ?4",
                &[json!(now), json!(user.id), json!(sync_version), json!(id)],
            )
            .await?;
            if let Some(pts) = points {
                if pts != 0 {
                    let _ = crate::routes::circles::add_points(db, user.id, user.circle_id, pts, user.id).await;
                }
            }
            Ok(tool_result(json!({ "message": "Chore completed" }), false))
        }
        "delete_chore" => {
            let res = execute(
                db,
                "DELETE FROM chores WHERE id = ?1 AND circle_id = ?2",
                &[json!(id), json!(user.circle_id)],
            )
            .await?;
            if res.changes == 0 {
                return Ok(tool_result(json!({ "error": "Chore not found" }), true));
            }
            let _ = execute(db, "DELETE FROM chore_assignees WHERE chore_id = ?1", &[json!(id)]).await;
            let _ = execute(db, "DELETE FROM chore_labels WHERE chore_id = ?1", &[json!(id)]).await;
            let _ = execute(db, "DELETE FROM sub_tasks WHERE chore_id = ?1", &[json!(id)]).await;
            Ok(tool_result(json!({ "message": "Chore deleted" }), false))
        }
        "list_things" => {
            let rows = query(db, "SELECT * FROM things WHERE circle_id = ?1 ORDER BY id", &[json!(user.circle_id)]).await?;
            let out: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "id": db::i64_of(r, "id"),
                        "name": db::str_of(r, "name"),
                        "state": db::str_of(r, "state"),
                        "type": db::str_of(r, "type"),
                    })
                })
                .collect();
            Ok(tool_result(Value::Array(out), false))
        }
        "update_thing_state" => {
            let state = args.get("state").map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            }).unwrap_or_default();
            let res = execute(
                db,
                "UPDATE things SET state = ?1, updated_at = ?2 WHERE id = ?3 AND circle_id = ?4",
                &[json!(state), json!(now_iso()), json!(id), json!(user.circle_id)],
            )
            .await?;
            if res.changes == 0 {
                return Ok(tool_result(json!({ "error": "Thing not found" }), true));
            }
            Ok(tool_result(json!({ "message": "Thing state updated" }), false))
        }
        other => Ok(tool_result(json!({ "error": format!("Unknown tool: {other}") }), true)),
    }
}

pub async fn handle_mcp(mut req: Request, env: Env) -> ApiResult<Response> {
    let user = crate::auth::authenticate(&req, &env, "").await?;
    let db = db::database(&env)?;
    let body = body_json(&mut req).await?;

    let method = body.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    let result: Option<Value> = match method {
        "initialize" => Some(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "donetick", "version": "1.0.0" },
        })),
        "notifications/initialized" => None,
        "ping" => Some(json!({})),
        "tools/list" => Some(json!({ "tools": tool_defs() })),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let out = match call_tool(&db, &user, name, &args).await {
                Ok(v) => v,
                Err(e) => tool_result(json!({ "error": e.message }), true),
            };
            Some(out)
        }
        _ => Some(json!({})),
    };

    let Some(result) = result else {
        // Notification: no response body expected.
        return Ok(Response::from_bytes(Vec::new())?.with_status(202));
    };
    ok_json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// GET /mcp is not allowed; MCP uses POST only.
pub fn method_not_allowed() -> ApiResult<Response> {
    Err(ApiError::new(405, "Method not allowed"))
}
