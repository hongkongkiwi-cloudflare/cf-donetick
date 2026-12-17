use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{auth_user, body_json, i64_field, ok_json, parse_id, query_param, res_json, str_field};
use serde_json::{json, Value};
use worker::*;

fn file_json(row: &Value) -> Value {
    json!({
        "id": db::i64_of(row, "id"),
        "userId": db::i64_of(row, "user_id"),
        "circleId": db::i64_of(row, "circle_id"),
        "choreId": row.get("chore_id").cloned().unwrap_or(Value::Null),
        "fileKey": db::str_of(row, "file_key"),
        "fileName": db::str_of(row, "file_name"),
        "contentType": db::str_of(row, "content_type"),
        "fileSize": db::i64_of(row, "file_size"),
        "isDraft": db::bool_of(row, "is_draft"),
        "createdAt": db::str_of(row, "created_at"),
        "url": format!("/api/v1/assets/{}", db::str_of(row, "file_key")),
    })
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// POST /api/v1/assets/chore — multipart upload of a chore attachment to R2.
pub async fn upload_chore_asset(mut req: Request, env: Env, _ctx: &Context) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let form = req.form_data().await.map_err(|e| ApiError::bad_request(format!("Invalid form data: {e}")))?;
    let file = match form.get("file") {
        Some(FormEntry::File(f)) => f,
        _ => return Err(ApiError::bad_request("Invalid request: file is required")),
    };
    let bytes = file.bytes().await.map_err(|e| ApiError::internal(e.to_string()))?;
    if bytes.is_empty() {
        return Err(ApiError::bad_request("File is empty"));
    }
    if bytes.len() > 10 * 1024 * 1024 {
        return Err(ApiError::bad_request("File is too large (max 10 MB)"));
    }
    let original_name = file.name();
    let filename = sanitize_name(&original_name);
    let content_type = file.type_();
    let key = format!("chores/{}/{}/{}", user.circle_id, auth_random(), filename);
    let bucket = env.bucket("ASSETS").map_err(|e| ApiError::internal(format!("R2 binding ASSETS: {e}")))?;
    bucket
        .put(&key, bytes.clone())
        .http_metadata(HttpMetadata {
            content_type: Some(content_type.clone()),
            ..Default::default()
        })
        .execute()
        .await
        .map_err(|e| ApiError::internal(format!("R2 upload failed: {e}")))?;

    let chore_id = form
        .get_field("choreId")
        .and_then(|s| s.parse::<i64>().ok());
    let draft_id = form.get_field("draftId").filter(|s| !s.is_empty());
    let now = now_iso();
    let inserted = execute(
        &db,
        "INSERT INTO storage_files (user_id, circle_id, chore_id, draft_id, file_key, file_name, content_type, file_size, is_draft, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        &[
            json!(user.id),
            json!(user.circle_id),
            json!(chore_id),
            json!(draft_id),
            json!(key),
            json!(original_name),
            json!(content_type),
            json!(bytes.len() as i64),
            db::int_bool(chore_id.is_none()),
            json!(now),
        ],
    )
    .await?;
    execute(
        &db,
        "INSERT INTO storage_usages (user_id, circle_id, used_bytes) VALUES (?1, ?2, ?3) ON CONFLICT(user_id) DO UPDATE SET used_bytes = used_bytes + excluded.used_bytes, circle_id = excluded.circle_id",
        &[json!(user.id), json!(user.circle_id), json!(bytes.len() as i64)],
    )
    .await?;
    let row = first(&db, "SELECT * FROM storage_files WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    res_json(row.as_ref().map(file_json).unwrap_or(Value::Null))
}

fn auth_random() -> String {
    crate::auth::random_hex(8)
}

/// DELETE /api/v1/assets/chore?fileId= or ?key= — remove a draft attachment.
pub async fn delete_draft_attachment(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let file_id = query_param(&req, "fileId").and_then(|s| s.parse::<i64>().ok());
    let key = query_param(&req, "key");
    let row = match (file_id, key) {
        (Some(id), _) => first(
            &db,
            "SELECT * FROM storage_files WHERE id = ?1 AND circle_id = ?2",
            &[json!(id), json!(user.circle_id)],
        )
        .await?,
        (_, Some(k)) => first(
            &db,
            "SELECT * FROM storage_files WHERE file_key = ?1 AND circle_id = ?2",
            &[json!(k), json!(user.circle_id)],
        )
        .await?,
        _ => return Err(ApiError::bad_request("Invalid request")),
    }
    .ok_or_else(|| ApiError::not_found("Attachment not found"))?;
    let file_key = db::str_of(&row, "file_key").to_string();
    if let Ok(bucket) = env.bucket("ASSETS") {
        let _ = bucket.delete(&file_key).await;
    }
    execute(&db, "DELETE FROM storage_files WHERE id = ?1", &[json!(db::i64_of(&row, "id"))]).await?;
    execute(
        &db,
        "UPDATE storage_usages SET used_bytes = MAX(0, used_bytes - ?1) WHERE user_id = ?2",
        &[json!(db::i64_of(&row, "file_size")), json!(user.id)],
    )
    .await?;
    ok_json(json!({}))
}

pub async fn list_chore_attachments(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    if first(&db, "SELECT id FROM chores WHERE id = ?1 AND circle_id = ?2", &[json!(chore_id), json!(user.circle_id)]).await?.is_none() {
        return Err(ApiError::not_found("Chore not found"));
    }
    let rows = query(
        &db,
        "SELECT * FROM storage_files WHERE chore_id = ?1 AND circle_id = ?2 ORDER BY id",
        &[json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(file_json).collect()))
}

pub async fn delete_chore_attachment(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let file_id = query_param(&req, "fileId").and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
    let row = first(
        &db,
        "SELECT * FROM storage_files WHERE id = ?1 AND chore_id = ?2 AND circle_id = ?3",
        &[json!(file_id), json!(chore_id), json!(user.circle_id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("Attachment not found"))?;
    if let Ok(bucket) = env.bucket("ASSETS") {
        let _ = bucket.delete(db::str_of(&row, "file_key")).await;
    }
    execute(&db, "DELETE FROM storage_files WHERE id = ?1", &[json!(file_id)]).await?;
    execute(
        &db,
        "UPDATE storage_usages SET used_bytes = MAX(0, used_bytes - ?1) WHERE user_id = ?2",
        &[json!(db::i64_of(&row, "file_size")), json!(user.id)],
    )
    .await?;
    ok_json(json!({}))
}

/// GET /api/v1/assets/* — serve an object from R2.
pub async fn serve_asset(req: Request, env: Env, rest: &[String]) -> ApiResult<Response> {
    let _user = crate::auth::authenticate(&req, &env, "chores:read").await?;
    let key = rest.join("/");
    if key.is_empty() {
        return Err(ApiError::bad_request("Invalid request"));
    }
    let bucket = env.bucket("ASSETS").map_err(|e| ApiError::internal(e.to_string()))?;
    let obj = bucket
        .get(&key)
        .execute()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found("File not found"))?;
    let content_type = obj
        .http_metadata()
        .content_type
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let bytes = obj
        .body()
        .ok_or_else(|| ApiError::not_found("File not found"))?
        .bytes()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let headers = Headers::new();
    headers.set("content-type", &content_type)?;
    headers.set("cache-control", "private, max-age=3600")?;
    Ok(Response::from_bytes(bytes)?.with_headers(headers))
}

/// GET /api/v1/files?key=... — redirect/sign helper (serves the object directly here).
pub async fn redirect_asset(req: Request, env: Env) -> ApiResult<Response> {
    let key = query_param(&req, "key").or_else(|| query_param(&req, "fileKey")).unwrap_or_default();
    if key.is_empty() {
        return Err(ApiError::bad_request("Invalid request"));
    }
    serve_asset(req, env, &key.split('/').map(|s| s.to_string()).collect::<Vec<_>>()).await
}

pub async fn sign_asset(req: Request, env: Env) -> ApiResult<Response> {
    let _user = crate::auth::authenticate(&req, &env, "chores:read").await?;
    let key = query_param(&req, "key").or_else(|| query_param(&req, "fileKey")).unwrap_or_default();
    if key.is_empty() {
        return Err(ApiError::bad_request("Invalid request"));
    }
    ok_json(json!({ "url": format!("/api/v1/assets/{key}"), "key": key }))
}

// ── Devices ─────────────────────────────────────────────────────────────────

pub async fn register_device_token(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let body = body_json(&mut req).await?;
    let token = str_field(&body, "token").unwrap_or_default();
    let device_id = str_field(&body, "deviceId").unwrap_or_default();
    if token.is_empty() || device_id.is_empty() {
        return Err(ApiError::bad_request("Invalid request: token and deviceId are required"));
    }
    let platform = str_field(&body, "platform").unwrap_or_default();
    let app_version = str_field(&body, "appVersion").unwrap_or_default();
    let device_model = str_field(&body, "deviceModel").unwrap_or_default();
    let now = now_iso();
    execute(
        &db,
        "INSERT INTO user_device_tokens (user_id, token, device_id, platform, app_version, device_model, is_active, last_active_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7) ON CONFLICT(user_id, device_id) DO UPDATE SET token = excluded.token, platform = excluded.platform, app_version = excluded.app_version, device_model = excluded.device_model, is_active = 1, last_active_at = excluded.last_active_at",
        &[
            json!(user.id),
            json!(token),
            json!(device_id),
            json!(platform),
            json!(app_version),
            json!(device_model),
            json!(now),
        ],
    )
    .await?;
    ok_json(json!({}))
}

pub async fn unregister_device_token(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let device_id = query_param(&req, "deviceId").unwrap_or_default();
    if device_id.is_empty() {
        return Err(ApiError::bad_request("Invalid request"));
    }
    execute(
        &db,
        "DELETE FROM user_device_tokens WHERE user_id = ?1 AND device_id = ?2",
        &[json!(user.id), json!(device_id)],
    )
    .await?;
    ok_json(json!({}))
}

pub async fn get_device_tokens(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let rows = query(
        &db,
        "SELECT id, user_id, device_id, platform, app_version, device_model, is_active, last_active_at, created_at FROM user_device_tokens WHERE user_id = ?1 ORDER BY id",
        &[json!(user.id)],
    )
    .await?;
    let out: Vec<Value> = rows
        .iter()
        .map(|d| {
            json!({
                "id": db::i64_of(d, "id"),
                "userId": db::i64_of(d, "user_id"),
                "deviceId": db::str_of(d, "device_id"),
                "platform": db::str_of(d, "platform"),
                "appVersion": db::str_of(d, "app_version"),
                "deviceModel": db::str_of(d, "device_model"),
                "isActive": db::bool_of(d, "is_active"),
                "lastActiveAt": db::str_of(d, "last_active_at"),
                "createdAt": db::str_of(d, "created_at"),
            })
        })
        .collect();
    res_json(Value::Array(out))
}

pub async fn get_device_count(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(
        &db,
        "SELECT COUNT(*) AS c FROM user_device_tokens WHERE user_id = ?1 AND is_active = 1",
        &[json!(user.id)],
    )
    .await?;
    ok_json(json!({ "res": row.as_ref().map(|r| db::i64_of(r, "c")).unwrap_or(0) }))
}

pub async fn update_device_activity(req: Request, env: Env, device_id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    execute(
        &db,
        "UPDATE user_device_tokens SET last_active_at = ?1 WHERE user_id = ?2 AND device_id = ?3",
        &[json!(now_iso()), json!(user.id), json!(device_id)],
    )
    .await?;
    ok_json(json!({}))
}

// ── Sync ────────────────────────────────────────────────────────────────────

pub async fn get_changes(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let since = query_param(&req, "since")
        .or_else(|| query_param(&req, "sinceVersion"))
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    const LIMIT: usize = 200;

    let chore_rows = query(
        &db,
        "SELECT * FROM chores WHERE circle_id = ?1 AND sync_version > ?2 ORDER BY sync_version",
        &[json!(user.circle_id), json!(since)],
    )
    .await?;
    let mut chores = Vec::new();
    for row in &chore_rows {
        if crate::routes::chores::can_view_chore(&db, row, &user).await? {
            chores.push(crate::routes::chores::chore_json(&db, row, true).await?);
        }
    }
    let has_more_chores = chores.len() > LIMIT;
    if has_more_chores {
        chores.truncate(LIMIT);
    }

    let history_rows = query(
        &db,
        "SELECT h.* FROM chore_histories h JOIN chores c ON c.id = h.chore_id WHERE c.circle_id = ?1 AND h.sync_version > ?2 ORDER BY h.sync_version",
        &[json!(user.circle_id), json!(since)],
    )
    .await?;
    let mut visibility: std::collections::HashMap<i64, bool> = std::collections::HashMap::new();
    let mut histories = Vec::new();
    for row in history_rows {
        let cid = db::i64_of(&row, "chore_id");
        let allowed = if let Some(v) = visibility.get(&cid) {
            *v
        } else {
            let row_for = crate::routes::chores::load_chore_row(&db, cid, user.circle_id).await?;
            let ok = match row_for {
                Some(c) => crate::routes::chores::can_view_chore(&db, &c, &user).await?,
                None => false,
            };
            visibility.insert(cid, ok);
            ok
        };
        if allowed {
            histories.push(row);
        }
    }
    let has_more_histories = histories.len() > LIMIT;
    if has_more_histories {
        histories.truncate(LIMIT);
    }

    let chore_tombstones = query(
        &db,
        "SELECT * FROM tombstones WHERE circle_id = ?1 AND entity_type = 1 AND sync_version > ?2 AND (user_id IS NULL OR user_id = ?3) ORDER BY sync_version",
        &[json!(user.circle_id), json!(since), json!(user.id)],
    )
    .await?;
    let has_more_chore_tombstones = chore_tombstones.len() > LIMIT;
    let chore_tombstones = chore_tombstones.into_iter().take(LIMIT).collect::<Vec<_>>();

    let history_tombstones = query(
        &db,
        "SELECT * FROM tombstones WHERE circle_id = ?1 AND entity_type = 2 AND sync_version > ?2 AND (user_id IS NULL OR user_id = ?3) ORDER BY sync_version",
        &[json!(user.circle_id), json!(since), json!(user.id)],
    )
    .await?;
    let has_more_history_tombstones = history_tombstones.len() > LIMIT;
    let history_tombstones = history_tombstones.into_iter().take(LIMIT).collect::<Vec<_>>();

    let has_more = has_more_chores
        || has_more_histories
        || has_more_chore_tombstones
        || has_more_history_tombstones;

    let mut cursor = since;
    if has_more {
        // Stop at the lowest version of any truncated stream so nothing is skipped.
        let mut truncated: Vec<i64> = Vec::new();
        if has_more_chores {
            if let Some(last) = chores.last() {
                truncated.push(db::i64_of(last, "sync_version"));
            }
        }
        if has_more_histories {
            if let Some(last) = histories.last() {
                truncated.push(db::i64_of(last, "sync_version"));
            }
        }
        if has_more_chore_tombstones {
            if let Some(last) = chore_tombstones.last() {
                truncated.push(db::i64_of(last, "sync_version"));
            }
        }
        if has_more_history_tombstones {
            if let Some(last) = history_tombstones.last() {
                truncated.push(db::i64_of(last, "sync_version"));
            }
        }
        if let Some(min) = truncated.into_iter().min() {
            cursor = min;
            chores.retain(|c| db::i64_of(c, "sync_version") <= cursor);
            histories.retain(|h| db::i64_of(h, "sync_version") <= cursor);
            let chore_tombstones: Vec<_> = chore_tombstones
                .into_iter()
                .filter(|t| db::i64_of(t, "sync_version") <= cursor)
                .collect();
            let history_tombstones: Vec<_> = history_tombstones
                .into_iter()
                .filter(|t| db::i64_of(t, "sync_version") <= cursor)
                .collect();
            return sync_response(chores, histories, chore_tombstones, history_tombstones, cursor, has_more);
        }
    } else {
        // All streams are drained. Advance to the highest version sent.
        let mut max_seen = 0i64;
        for c in chores.iter().chain(histories.iter()) {
            let v = db::i64_of(c, "sync_version");
            if v > max_seen {
                max_seen = v;
            }
        }
        for t in chore_tombstones.iter().chain(history_tombstones.iter()) {
            let v = db::i64_of(t, "sync_version");
            if v > max_seen {
                max_seen = v;
            }
        }
        if max_seen > 0 {
            cursor = max_seen;
        }
    }
    sync_response(chores, histories, chore_tombstones, history_tombstones, cursor, has_more)
}

fn sync_response(
    chores: Vec<Value>,
    histories: Vec<Value>,
    chore_tombstones: Vec<Value>,
    history_tombstones: Vec<Value>,
    cursor: i64,
    has_more: bool,
) -> ApiResult<Response> {
    let deleted_chores: Vec<i64> = chore_tombstones.iter().map(|t| db::i64_of(t, "entity_id")).collect();
    let deleted_histories: Vec<i64> = history_tombstones.iter().map(|t| db::i64_of(t, "entity_id")).collect();
    ok_json(json!({
        "changes": {
            "chores": chores,
            "choreHistories": histories,
        },
        "deletions": {
            "chores": deleted_chores,
            "choreHistories": deleted_histories,
        },
        "cursor": cursor,
        "hasMore": has_more,
    }))
}

// ── Calendar (iCal feed) ────────────────────────────────────────────────────

pub async fn get_calendar_url(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(
        &db,
        "SELECT * FROM calendar_tokens WHERE user_id = ?1 ORDER BY id DESC LIMIT 1",
        &[json!(user.id)],
    )
    .await?;
    if let Some(row) = row {
        return ok_json(json!({ "res": { "token": db::str_of(&row, "token"), "url": calendar_path(db::str_of(&row, "token")) } }));
    }
    create_calendar_url_internal(&db, user.id).await
}

pub async fn create_calendar_url(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    create_calendar_url_internal(&db, user.id).await
}

async fn create_calendar_url_internal(db: &D1Database, user_id: i64) -> ApiResult<Response> {
    let token = crate::auth::random_hex(24);
    execute(
        db,
        "INSERT INTO calendar_tokens (user_id, token, created_at) VALUES (?1, ?2, ?3)",
        &[json!(user_id), json!(token), json!(now_iso())],
    )
    .await?;
    ok_json(json!({ "res": { "token": token, "url": calendar_path(&token) } }))
}

fn calendar_path(token: &str) -> String {
    format!("/api/v1/chores/calendar/{token}")
}

pub async fn rotate_calendar_url(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    execute(&db, "DELETE FROM calendar_tokens WHERE user_id = ?1", &[json!(user.id)]).await?;
    create_calendar_url_internal(&db, user.id).await
}

pub async fn revoke_calendar_url(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    execute(&db, "DELETE FROM calendar_tokens WHERE user_id = ?1", &[json!(user.id)]).await?;
    ok_json(json!({}))
}

fn ics_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n").replace(',', "\\,").replace(';', "\\;")
}

/// GET /api/v1/chores/calendar/:token — public read-only iCalendar feed.
pub async fn serve_calendar(env: Env, token: &str) -> ApiResult<Response> {
    let db = db::database(&env)?;
    let row = first(&db, "SELECT * FROM calendar_tokens WHERE token = ?1", &[json!(token)])
        .await?
        .ok_or_else(|| ApiError::not_found("Invalid calendar token"))?;
    let user_id = db::i64_of(&row, "user_id");
    let user = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .ok_or_else(|| ApiError::not_found("User not found"))?;
    let circle_id = db::i64_of(&user, "circle_id");
    let chores = query(
        &db,
        "SELECT * FROM chores WHERE circle_id = ?1 AND is_active = 1 AND next_due_date IS NOT NULL ORDER BY next_due_date",
        &[json!(circle_id)],
    )
    .await?;
    let mut ics = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Donetick//EN\r\nCALSCALE:GREGORIAN\r\n");
    for c in &chores {
        let due = db::str_of(c, "next_due_date");
        let Some(dt) = db::parse_iso(due) else { continue };
        let stamp = dt.format("%Y%m%dT%H%M%SZ").to_string();
        ics.push_str("BEGIN:VEVENT\r\n");
        ics.push_str(&format!("UID:chore-{}@donetick\r\n", db::i64_of(c, "id")));
        ics.push_str(&format!("DTSTAMP:{}\r\n", chrono::Utc::now().format("%Y%m%dT%H%M%SZ")));
        ics.push_str(&format!("DTSTART:{stamp}\r\n"));
        ics.push_str(&format!("SUMMARY:{}\r\n", ics_escape(db::str_of(c, "name"))));
        if let Some(desc) = db::opt_str(c, "description") {
            ics.push_str(&format!("DESCRIPTION:{}\r\n", ics_escape(&desc)));
        }
        ics.push_str("END:VEVENT\r\n");
    }
    ics.push_str("END:VCALENDAR\r\n");
    let headers = Headers::new();
    headers.set("content-type", "text/calendar; charset=utf-8")?;
    headers.set("cache-control", "no-cache")?;
    Ok(Response::from_bytes(ics.into_bytes())?.with_headers(headers))
}
