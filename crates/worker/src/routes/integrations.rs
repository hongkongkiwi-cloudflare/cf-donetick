// Optional integrations: Google Calendar two-way sync, AI task suggestions,
// and location reminders.
use crate::auth::{self, CurrentUser};
use crate::db::{self, execute, first, now_iso, query};
use crate::error::{ApiError, ApiResult};
use crate::httpc;
use crate::routes::{
    auth_user, body_json, chores, i64_field, ok_json, parse_id, query_param, res_json,
    status_json, str_field,
};
use serde_json::{json, Value};
use worker::*;

fn env_str(env: &Env, name: &str) -> String {
    env.var(name).ok().map(|v| v.to_string()).unwrap_or_default()
}

fn env_secret(env: &Env, name: &str) -> String {
    if let Ok(v) = env.secret(name) {
        let s = v.to_string();
        if !s.is_empty() {
            return s;
        }
    }
    env_str(env, name)
}

fn google_client_secret(env: &Env) -> String {
    let specific = env_secret(env, "GOOGLE_CALENDAR_CLIENT_SECRET");
    if specific.is_empty() {
        env_secret(env, "GOOGLE_CLIENT_SECRET")
    } else {
        specific
    }
}

fn request_origin(req: &Request) -> String {
    match req.url() {
        Ok(u) => match u.port() {
            Some(p) => format!("{}://{}:{}", u.scheme(), u.host_str().unwrap_or(""), p),
            None => format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")),
        },
        Err(_) => String::new(),
    }
}

// ── Google Calendar two-way sync ────────────────────────────────────────────

/// POST/GET /api/v1/calendar/google/connect — returns the Google OAuth URL.
pub async fn google_connect(req: Request, env: Env) -> ApiResult<Response> {
    let (user, _db) = auth_user(&req, &env, "profile:read").await?;
    let client_id = env_secret(&env, "GOOGLE_CALENDAR_CLIENT_ID");
    let client_id = if client_id.is_empty() {
        env_secret(&env, "GOOGLE_CLIENT_ID")
    } else {
        client_id
    };
    if client_id.is_empty() {
        return Err(ApiError::new(503, "Google Calendar is not configured"));
    }
    let redirect = {
        let configured = env_str(&env, "GOOGLE_CALENDAR_REDIRECT_URI");
        if configured.is_empty() {
            format!("{}/api/v1/calendar/google/callback", request_origin(&req))
        } else {
            configured
        }
    };
    let state = auth::random_hex(24);
    let kv = env.kv("CACHE").map_err(|e| ApiError::internal(format!("KV CACHE: {e}")))?;
    kv.put(&format!("gcal_state:{state}"), user.id.to_string())
        .map_err(|e| ApiError::internal(format!("KV put failed: {e}")))?
        .expiration_ttl(600)
        .execute()
        .await
        .map_err(|e| ApiError::internal(format!("KV put failed: {e}")))?;
    let scope = "https://www.googleapis.com/auth/calendar openid email";
    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&state={}",
        httpc::url_encode(&client_id),
        httpc::url_encode(&redirect),
        httpc::url_encode(scope),
        httpc::url_encode(&state),
    );
    ok_json(json!({ "authUrl": auth_url, "state": state, "redirectUri": redirect }))
}

/// GET /api/v1/calendar/google/callback?code=&state=
pub async fn google_callback(req: Request, env: Env) -> ApiResult<Response> {
    let code = query_param(&req, "code").unwrap_or_default();
    let state = query_param(&req, "state").unwrap_or_default();
    if code.is_empty() || state.is_empty() {
        return Err(ApiError::bad_request("Invalid request: code and state are required"));
    }
    let kv = env.kv("CACHE").map_err(|e| ApiError::internal(format!("KV CACHE: {e}")))?;
    let key = format!("gcal_state:{state}");
    let user_id = match kv.get(&key).text().await {
        Ok(Some(v)) => v.parse::<i64>().map_err(|_| ApiError::unauthorized("Invalid state"))?,
        _ => return Err(ApiError::unauthorized("Invalid or expired state")),
    };
    let _ = kv.delete(&key).await;
    let db = db::database(&env)?;
    let user = first(&db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .ok_or_else(|| ApiError::unauthorized("Invalid user"))?;
    let circle_id = db::i64_of(&user, "circle_id");
    let client_id = env_secret(&env, "GOOGLE_CALENDAR_CLIENT_ID");
    let client_id = if client_id.is_empty() { env_secret(&env, "GOOGLE_CLIENT_ID") } else { client_id };
    let client_secret = google_client_secret(&env);
    if client_id.is_empty() || client_secret.is_empty() {
        return Err(ApiError::new(503, "Google Calendar is not configured"));
    }
    let redirect = {
        let configured = env_str(&env, "GOOGLE_CALENDAR_REDIRECT_URI");
        if configured.is_empty() {
            format!("{}/api/v1/calendar/google/callback", request_origin(&req))
        } else {
            configured
        }
    };
    let resp = httpc::post_form(
        "https://oauth2.googleapis.com/token",
        vec![],
        &[
            ("code", &code),
            ("client_id", &client_id),
            ("client_secret", &client_secret),
            ("redirect_uri", &redirect),
            ("grant_type", "authorization_code"),
        ],
    )
    .await?;
    if resp.status >= 400 {
        return Err(ApiError::bad_request("Google rejected the authorization code"));
    }
    let access_token = resp.body.get("access_token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let refresh_token = resp.body.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if access_token.is_empty() {
        return Err(ApiError::internal("Google did not return an access token"));
    }
    let expires_in = resp.body.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(expires_in))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let existing = first(
        &db,
        "SELECT id, refresh_token FROM calendar_integrations WHERE user_id = ?1 AND provider = 'google'",
        &[json!(user_id)],
    )
    .await?;
    let refresh = if refresh_token.is_empty() {
        existing
            .as_ref()
            .map(|r| db::str_of(r, "refresh_token").to_string())
            .unwrap_or_default()
    } else {
        refresh_token
    };
    let now = now_iso();
    if existing.is_some() {
        execute(
            &db,
            "UPDATE calendar_integrations SET circle_id = ?1, refresh_token = ?2, access_token = ?3, token_expires_at = ?4, is_active = 1, updated_at = ?5 WHERE user_id = ?6 AND provider = 'google'",
            &[json!(circle_id), json!(refresh), json!(access_token), json!(expires_at), json!(now), json!(user_id)],
        )
        .await?;
    } else {
        execute(
            &db,
            "INSERT INTO calendar_integrations (user_id, circle_id, provider, refresh_token, access_token, token_expires_at, calendar_id, is_active, created_at, updated_at) VALUES (?1, ?2, 'google', ?3, ?4, ?5, 'primary', 1, ?6, ?6)",
            &[json!(user_id), json!(circle_id), json!(refresh), json!(access_token), json!(expires_at), json!(now)],
        )
        .await?;
    }
    ok_json(json!({ "connected": true, "provider": "google", "calendarId": "primary" }))
}

pub async fn google_status(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let row = first(
        &db,
        "SELECT * FROM calendar_integrations WHERE user_id = ?1 AND provider = 'google'",
        &[json!(user.id)],
    )
    .await?;
    let out = match row {
        Some(r) => json!({
            "connected": db::bool_of(&r, "is_active"),
            "provider": "google",
            "calendarId": db::str_of(&r, "calendar_id"),
            "lastSyncAt": r.get("last_sync_at").cloned().unwrap_or(Value::Null),
            "hasSyncToken": db::opt_str(&r, "sync_token").map(|s| !s.is_empty()).unwrap_or(false),
        }),
        None => json!({ "connected": false, "provider": "google" }),
    };
    ok_json(json!({ "res": out }))
}

pub async fn google_disconnect(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    execute(
        &db,
        "DELETE FROM calendar_integrations WHERE user_id = ?1 AND provider = 'google'",
        &[json!(user.id)],
    )
    .await?;
    ok_json(json!({ "connected": false, "provider": "google" }))
}

async fn google_access_token(env: &Env, db: &D1Database, row: &Value) -> ApiResult<String> {
    let access = db::str_of(row, "access_token").to_string();
    let expires = db::opt_str(row, "token_expires_at").and_then(|s| db::parse_iso(&s));
    if !access.is_empty() {
        if let Some(exp) = expires {
            if exp > chrono::Utc::now() + chrono::Duration::seconds(60) {
                return Ok(access);
            }
        }
    }
    let refresh = db::str_of(row, "refresh_token").to_string();
    let client_id = env_secret(env, "GOOGLE_CALENDAR_CLIENT_ID");
    let client_id = if client_id.is_empty() { env_secret(env, "GOOGLE_CLIENT_ID") } else { client_id };
    let client_secret = google_client_secret(env);
    if refresh.is_empty() || client_id.is_empty() || client_secret.is_empty() {
        return Err(ApiError::new(503, "Google Calendar is not configured"));
    }
    let resp = httpc::post_form(
        "https://oauth2.googleapis.com/token",
        vec![],
        &[
            ("client_id", &client_id),
            ("client_secret", &client_secret),
            ("refresh_token", &refresh),
            ("grant_type", "refresh_token"),
        ],
    )
    .await?;
    let token = resp
        .body
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::internal("Google token refresh failed"))?
        .to_string();
    let expires_in = resp.body.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(expires_in))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = execute(
        db,
        "UPDATE calendar_integrations SET access_token = ?1, token_expires_at = ?2, updated_at = ?3 WHERE id = ?4",
        &[json!(token), json!(expires_at), json!(now_iso()), json!(db::i64_of(row, "id"))],
    )
    .await;
    Ok(token)
}

/// Build a Google Calendar event body from a chore row.
pub fn calendar_event_body(chore: &Value) -> Value {
    let name = db::str_of(chore, "name");
    let description = db::opt_str(chore, "description").unwrap_or_default();
    let due = db::opt_str(chore, "next_due_date").unwrap_or_default();
    let duration = db::opt_i64(chore, "duration_minutes").unwrap_or(30).max(1);
    let end = db::parse_iso(&due)
        .map(|d| (d + chrono::Duration::minutes(duration)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| due.clone());
    json!({
        "summary": name,
        "description": description,
        "start": { "dateTime": due },
        "end": { "dateTime": end },
        "extendedProperties": { "private": { "donetickChoreId": db::i64_of(chore, "id").to_string() } },
        "source": { "title": "Donetick", "url": "https://donetick.com" },
    })
}

/// Sync chores to Google Calendar and import Google events as chores.
pub async fn sync_google_calendar(env: &Env, db: &D1Database, row: &Value) -> ApiResult<Value> {
    let token = google_access_token(env, db, row).await?;
    let auth_header = vec![("Authorization".to_string(), format!("Bearer {token}"))];
    let user_id = db::i64_of(row, "user_id");
    let circle_id = db::i64_of(row, "circle_id");
    let calendar_id = {
        let c = db::str_of(row, "calendar_id").to_string();
        if c.is_empty() { "primary".to_string() } else { c }
    };
    let cal = httpc::url_encode(&calendar_id);
    let base = format!("https://www.googleapis.com/calendar/v3/calendars/{cal}/events");

    // Push: chores with a due date become calendar events.
    let chores_rows = query(
        db,
        "SELECT * FROM chores WHERE is_active = 1 AND circle_id = ?1 AND next_due_date IS NOT NULL AND next_due_date != '' AND (created_by = ?2 OR assigned_to = ?2) ORDER BY id LIMIT 50",
        &[json!(circle_id), json!(user_id)],
    )
    .await?;
    let mut pushed = 0i64;
    for chore in &chores_rows {
        let body = calendar_event_body(chore);
        let event_id = db::opt_str(chore, "external_calendar_event_id").unwrap_or_default();
        let resp = if event_id.is_empty() && db::str_of(chore, "external_source") != "google_calendar" {
            let url = base.clone();
            httpc::post_json(&url, auth_header.clone(), &body).await?
        } else if event_id.is_empty() {
            continue;
        } else {
            let url = format!("{base}/{}", httpc::url_encode(&event_id));
            httpc::request(
                Method::Patch,
                &url,
                {
                    let mut h = auth_header.clone();
                    h.push(("Content-Type".into(), "application/json".into()));
                    h
                },
                Some(body.to_string()),
            )
            .await?
        };
        if (200..300).contains(&resp.status) {
            let new_id = resp.body.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !new_id.is_empty() && new_id != event_id {
                let _ = execute(
                    db,
                    "UPDATE chores SET external_calendar_event_id = ?1, external_calendar_id = ?2 WHERE id = ?3",
                    &[json!(new_id), json!(calendar_id), json!(db::i64_of(chore, "id"))],
                )
                .await;
            }
            pushed += 1;
        }
    }

    // Pull: fetch events from Google and import new ones as chores.
    let sync_token = db::opt_str(row, "sync_token").unwrap_or_default();
    let now = chrono::Utc::now();
    let mut pull_url = if sync_token.is_empty() {
        let time_min = (now - chrono::Duration::days(7))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let time_max = (now + chrono::Duration::days(30))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        format!(
            "{base}?singleEvents=true&maxResults=100&timeMin={}&timeMax={}",
            httpc::url_encode(&time_min),
            httpc::url_encode(&time_max)
        )
    } else {
        format!("{base}?singleEvents=true&maxResults=100&syncToken={}", httpc::url_encode(&sync_token))
    };
    let mut pulled = 0i64;
    let mut removed = 0i64;
    let mut next_sync: Option<String> = None;
    for _ in 0..5 {
        let resp = httpc::get_json(&pull_url, auth_header.clone()).await?;
        if resp.status == 410 {
            // Sync token expired: clear it and pull the window again next run.
            let _ = execute(
                db,
                "UPDATE calendar_integrations SET sync_token = NULL WHERE id = ?1",
                &[json!(db::i64_of(row, "id"))],
            )
            .await;
            break;
        }
        if resp.status >= 400 {
            break;
        }
        if let Some(t) = resp.body.get("nextSyncToken").and_then(|v| v.as_str()) {
            next_sync = Some(t.to_string());
        }
        let items = resp.body.get("items").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for item in &items {
            if item
                .get("extendedProperties")
                .and_then(|p| p.get("private"))
                .and_then(|p| p.get("donetickChoreId"))
                .is_some()
            {
                continue;
            }
            let event_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if event_id.is_empty() {
                continue;
            }
            let existing = first(
                db,
                "SELECT id FROM chores WHERE circle_id = ?1 AND external_calendar_event_id = ?2 LIMIT 1",
                &[json!(circle_id), json!(event_id)],
            )
            .await?;
            let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("confirmed");
            if status == "cancelled" {
                if let Some(c) = existing {
                    let _ = execute(
                        db,
                        "UPDATE chores SET is_active = 0, updated_at = ?1 WHERE id = ?2",
                        &[json!(now_iso()), json!(db::i64_of(&c, "id"))],
                    )
                    .await;
                    removed += 1;
                }
                continue;
            }
            let start = item
                .get("start")
                .and_then(|s| s.get("dateTime").or_else(|| s.get("date")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if start.is_empty() {
                continue;
            }
            let due = if start.len() == 10 {
                format!("{start}T00:00:00Z")
            } else {
                db::parse_iso(start)
                    .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
                    .unwrap_or_else(|| start.to_string())
            };
            let summary = item.get("summary").and_then(|v| v.as_str()).unwrap_or("Untitled event").to_string();
            let description = item.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if let Some(c) = existing {
                let _ = execute(
                    db,
                    "UPDATE chores SET name = ?1, description = ?2, next_due_date = ?3, updated_at = ?4 WHERE id = ?5",
                    &[json!(summary), json!(description), json!(due), json!(now_iso()), json!(db::i64_of(&c, "id"))],
                )
                .await;
            } else {
                let now_s = now_iso();
                let _ = execute(
                    db,
                    "INSERT INTO chores (name, description, frequency_type, frequency, next_due_date, is_active, circle_id, created_at, updated_at, created_by, updated_by, assigned_to, status, external_source, external_calendar_event_id, external_calendar_id, sync_version) VALUES (?1, ?2, 'once', 1, ?3, 1, ?4, ?5, ?5, ?6, ?6, ?6, 0, 'google_calendar', ?7, ?8, 1)",
                    &[json!(summary), json!(description), json!(due), json!(circle_id), json!(now_s), json!(user_id), json!(event_id), json!(calendar_id)],
                )
                .await;
                pulled += 1;
            }
        }
        match resp.body.get("nextPageToken").and_then(|v| v.as_str()) {
            Some(page) if !page.is_empty() => {
                pull_url = format!("{pull_url}&pageToken={}", httpc::url_encode(page));
            }
            _ => break,
        }
    }
    if let Some(t) = next_sync {
        let _ = execute(
            db,
            "UPDATE calendar_integrations SET sync_token = ?1, last_sync_at = ?2, updated_at = ?2 WHERE id = ?3",
            &[json!(t), json!(now_iso()), json!(db::i64_of(row, "id"))],
        )
        .await;
    } else {
        let _ = execute(
            db,
            "UPDATE calendar_integrations SET last_sync_at = ?1, updated_at = ?1 WHERE id = ?2",
            &[json!(now_iso()), json!(db::i64_of(row, "id"))],
        )
        .await;
    }
    Ok(json!({ "pushed": pushed, "pulled": pulled, "removed": removed }))
}

/// POST /api/v1/calendar/google/sync — run a sync for the current user.
pub async fn google_sync(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let row = first(
        &db,
        "SELECT * FROM calendar_integrations WHERE user_id = ?1 AND provider = 'google' AND is_active = 1",
        &[json!(user.id)],
    )
    .await?
    .ok_or_else(|| ApiError::bad_request("Google Calendar is not connected"))?;
    let result = sync_google_calendar(&env, &db, &row).await?;
    ok_json(json!({ "res": result }))
}

/// Run Google Calendar sync for all active integrations (cron).
pub async fn sync_all_calendars(env: &Env, db: &D1Database) -> ApiResult<usize> {
    let rows = query(
        db,
        "SELECT * FROM calendar_integrations WHERE provider = 'google' AND is_active = 1 ORDER BY id LIMIT 20",
        &[],
    )
    .await?;
    let mut count = 0usize;
    for row in &rows {
        if sync_google_calendar(env, db, row).await.is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

// ── AI task suggestions ─────────────────────────────────────────────────────

fn strip_code_fence(text: &str) -> String {
    let t = text.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t);
    t.trim().to_string()
}

fn normalize_suggestions(v: &Value) -> Vec<Value> {
    let arr = match v {
        Value::Array(a) => a.clone(),
        Value::Object(o) => o
            .get("suggestions")
            .or_else(|| o.get("tasks"))
            .or_else(|| o.get("subtasks"))
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default(),
        _ => vec![],
    };
    arr.into_iter()
        .filter_map(|item| match item {
            Value::String(s) if !s.trim().is_empty() => Some(json!({ "name": s })),
            Value::Object(o) => {
                let name = o
                    .get("name")
                    .or_else(|| o.get("title"))
                    .or_else(|| o.get("task"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if name.is_empty() {
                    None
                } else {
                    let mut out = serde_json::Map::new();
                    out.insert("name".into(), json!(name));
                    if let Some(d) = o.get("description").and_then(|x| x.as_str()) {
                        out.insert("description".into(), json!(d));
                    }
                    if let Some(p) = o.get("priority").and_then(|x| x.as_i64()) {
                        out.insert("priority".into(), json!(p));
                    }
                    if let Some(d) = o
                        .get("nextDueDate")
                        .or_else(|| o.get("dueDate"))
                        .or_else(|| o.get("due"))
                        .and_then(|x| x.as_str())
                    {
                        out.insert("nextDueDate".into(), json!(d));
                    }
                    Some(Value::Object(out))
                }
            }
            _ => None,
        })
        .collect()
}

async fn heuristic_suggestions(db: &D1Database, user: &CurrentUser) -> ApiResult<Vec<Value>> {
    let rows = query(
        db,
        "SELECT * FROM chores WHERE is_active = 1 AND circle_id = ?1 AND (assigned_to = ?2 OR assigned_to IS NULL OR assigned_to = 0) ORDER BY COALESCE(next_due_date, '9999') LIMIT 100",
        &[json!(user.circle_id), json!(user.id)],
    )
    .await?;
    let now = chrono::Utc::now();
    let mut out: Vec<Value> = Vec::new();
    for row in &rows {
        if out.len() >= 5 {
            break;
        }
        let name = db::str_of(row, "name");
        let due = db::opt_str(row, "next_due_date").and_then(|s| db::parse_iso(&s));
        let priority = db::i64_of(row, "priority");
        let condition = match due {
            Some(d) if d < now => json!(format!("Reschedule overdue task: {name}")),
            Some(d) if (d - now).num_hours() <= 24 => json!(format!("Finish today: {name}")),
            _ if db::bool_of(row, "is_inbox") => json!(format!("Plan inbox task: {name}")),
            _ if priority >= 3 => json!(format!("Prioritize high-priority task: {name}")),
            _ => continue,
        };
        let mut item = json!({ "name": condition, "reason": "heuristic" });
        if let Some(d) = due {
            item["nextDueDate"] = json!(d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
        out.push(item);
    }
    if out.is_empty() {
        out.push(json!({ "name": "Review your upcoming tasks", "reason": "heuristic" }));
        out.push(json!({ "name": "Plan the next project milestone", "reason": "heuristic" }));
        out.push(json!({ "name": "Clear your inbox", "reason": "heuristic" }));
    }
    Ok(out)
}

async fn call_ai(env: &Env, system: &str, user_prompt: &str) -> Option<Vec<Value>> {
    let key = env_secret(env, "AI_API_KEY");
    if key.is_empty() {
        return None;
    }
    let url = {
        let u = env_str(env, "AI_API_URL");
        if u.is_empty() { "https://api.openai.com/v1/chat/completions".to_string() } else { u }
    };
    let model = {
        let m = env_str(env, "AI_MODEL");
        if m.is_empty() { "gpt-4o-mini".to_string() } else { m }
    };
    let body = json!({
        "model": model,
        "messages": [
            {"role": "system", "content": system},
            {"role": "user", "content": user_prompt}
        ],
        "temperature": 0.3,
    });
    let resp = httpc::post_json(
        &url,
        vec![("Authorization".to_string(), format!("Bearer {key}"))],
        &body,
    )
    .await
    .ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let content = resp
        .body
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())?;
    let parsed: Value = serde_json::from_str(&strip_code_fence(content)).ok()?;
    let out = normalize_suggestions(&parsed);
    if out.is_empty() { None } else { Some(out) }
}

/// POST /api/v1/ai/suggest — suggest tasks, or break one task into subtasks.
pub async fn ai_suggest(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let body = body_json(&mut req).await?;
    let mode = str_field(&body, "mode").unwrap_or_else(|| "suggest".to_string());
    let prompt = str_field(&body, "prompt").unwrap_or_default();
    let chore_id = i64_field(&body, "choreId");
    let create = body.get("create").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut source = "heuristic";

    let suggestions: Vec<Value>;
    if mode == "breakdown" {
        let chore = match chore_id {
            Some(id) => first(
                &db,
                "SELECT * FROM chores WHERE id = ?1 AND circle_id = ?2",
                &[json!(id), json!(user.circle_id)],
            )
            .await?,
            None => None,
        };
        let (name, desc) = match &chore {
            Some(c) => (db::str_of(c, "name").to_string(), db::opt_str(c, "description").unwrap_or_default()),
            None => (prompt.clone(), String::new()),
        };
        if name.is_empty() {
            return Err(ApiError::bad_request("Invalid request: choreId or prompt is required"));
        }
        let ai_prompt = format!("Break this task into 3-6 concrete subtasks. Return JSON: {{\"subtasks\":[{{\"name\":\"...\"}}]}}. Task: {name}\nDetails: {desc}");
        if let Some(ai) = call_ai(&env, "You are a task planning assistant. Reply with JSON only.", &ai_prompt).await {
            suggestions = ai;
            source = "ai";
        } else {
            let mut parts: Vec<String> = desc
                .lines()
                .map(|l| l.trim().trim_start_matches(['-', '*', ' ']).to_string())
                .filter(|l| !l.is_empty())
                .collect();
            if parts.is_empty() {
                parts = vec![
                    format!("Plan: {name}"),
                    format!("Do the first step for: {name}"),
                    format!("Review and finish: {name}"),
                ];
            }
            suggestions = parts.into_iter().take(6).map(|s| json!({ "name": s })).collect();
        }
    } else {
        let ai_prompt = if prompt.is_empty() {
            let existing = query(
                &db,
                "SELECT name, next_due_date, priority, is_inbox FROM chores WHERE is_active = 1 AND circle_id = ?1 ORDER BY id DESC LIMIT 20",
                &[json!(user.circle_id)],
            )
            .await?;
            let names: Vec<String> = existing.iter().map(|r| db::str_of(r, "name").to_string()).collect();
            format!("Suggest 3-5 next tasks for this user. Existing tasks: {}. Return JSON: {{\"suggestions\":[{{\"name\":\"...\"}}]}}", names.join(", "))
        } else {
            format!("Suggest 3-5 tasks for this request: {prompt}. Return JSON: {{\"suggestions\":[{{\"name\":\"...\"}}]}}")
        };
        if let Some(ai) = call_ai(&env, "You are a helpful task planning assistant. Reply with JSON only.", &ai_prompt).await {
            suggestions = ai;
            source = "ai";
        } else {
            suggestions = heuristic_suggestions(&db, &user).await?;
        }
    }

    let mut created: Vec<Value> = Vec::new();
    if create {
        for (idx, s) in suggestions.iter().enumerate() {
            let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            if mode == "breakdown" {
                if let Some(cid) = chore_id {
                    let inserted = execute(
                        &db,
                        "INSERT INTO sub_tasks (chore_id, order_id, name) VALUES (?1, ?2, ?3)",
                        &[json!(cid), json!(idx as i64), json!(name)],
                    )
                    .await?;
                    created.push(json!({ "id": inserted.last_row_id, "name": name, "type": "subtask" }));
                }
            } else {
                let mut insert_body = json!({
                    "name": name,
                    "description": s.get("description").cloned().unwrap_or(json!("")),
                    "frequencyType": "once",
                    "frequency": 1,
                    "priority": s.get("priority").and_then(|v| v.as_i64()).unwrap_or(0),
                    "assignedTo": user.id,
                });
                if let Some(d) = s.get("nextDueDate").and_then(|v| v.as_str()) {
                    insert_body["nextDueDate"] = json!(d);
                }
                match chores::insert_chore_from_body(&db, &user, &insert_body, true).await {
                    Ok(cid) => created.push(json!({ "id": cid, "name": name, "type": "chore" })),
                    Err(e) => created.push(json!({ "name": name, "error": e.message })),
                }
            }
        }
    }
    ok_json(json!({ "res": { "source": source, "suggestions": suggestions }, "created": created }))
}

// ── Location reminders ──────────────────────────────────────────────────────

fn haversine_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6_371_000.0_f64;
    let p1 = lat1.to_radians();
    let p2 = lat2.to_radians();
    let dp = (lat2 - lat1).to_radians();
    let dl = (lon2 - lon1).to_radians();
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * r * a.sqrt().asin()
}

fn location_json(row: &Value) -> Value {
    json!({
        "id": db::i64_of(row, "id"),
        "choreId": db::i64_of(row, "chore_id"),
        "name": db::str_of(row, "name"),
        "latitude": row.get("latitude").and_then(|v| v.as_f64()).unwrap_or(0.0),
        "longitude": row.get("longitude").and_then(|v| v.as_f64()).unwrap_or(0.0),
        "radiusMeters": db::i64_of(row, "radius_m"),
        "triggerOnArrive": db::bool_of(row, "trigger_on_arrive"),
        "triggerOnLeave": db::bool_of(row, "trigger_on_leave"),
        "isActive": db::bool_of(row, "is_active"),
        "createdAt": db::str_of(row, "created_at"),
    })
}

pub async fn list_locations(req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let chore_id = parse_id(id)?;
    let rows = query(
        &db,
        "SELECT l.* FROM chore_locations l JOIN chores c ON c.id = l.chore_id WHERE l.chore_id = ?1 AND c.circle_id = ?2 ORDER BY l.id",
        &[json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    res_json(Value::Array(rows.iter().map(location_json).collect()))
}

pub async fn create_location(mut req: Request, env: Env, id: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let chore = chores::load_chore_row(&db, chore_id, user.circle_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Chore not found"))?;
    let _ = chore;
    let body = body_json(&mut req).await?;
    let lat = body.get("latitude").and_then(|v| v.as_f64());
    let lng = body.get("longitude").and_then(|v| v.as_f64());
    let (Some(lat), Some(lng)) = (lat, lng) else {
        return Err(ApiError::bad_request("Invalid request: latitude and longitude are required"));
    };
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lng) {
        return Err(ApiError::bad_request("Invalid request: coordinates are out of range"));
    }
    let radius = i64_field(&body, "radiusMeters")
        .or_else(|| i64_field(&body, "radiusM"))
        .unwrap_or(200)
        .clamp(10, 100_000);
    let name = str_field(&body, "name").unwrap_or_default();
    let arrive = body.get("triggerOnArrive").and_then(|v| v.as_bool()).unwrap_or(true);
    let leave = body.get("triggerOnLeave").and_then(|v| v.as_bool()).unwrap_or(false);
    let inserted = execute(
        &db,
        "INSERT INTO chore_locations (chore_id, circle_id, user_id, name, latitude, longitude, radius_m, trigger_on_arrive, trigger_on_leave, is_active, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10)",
        &[
            json!(chore_id),
            json!(user.circle_id),
            json!(user.id),
            json!(name),
            json!(lat),
            json!(lng),
            json!(radius),
            db::int_bool(arrive),
            db::int_bool(leave),
            json!(now_iso()),
        ],
    )
    .await?;
    let row = first(&db, "SELECT * FROM chore_locations WHERE id = ?1", &[json!(inserted.last_row_id)]).await?;
    status_json(201, json!({ "res": row.as_ref().map(location_json).unwrap_or(Value::Null) }))
}

pub async fn delete_location(req: Request, env: Env, id: &str, lid: &str) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:write").await?;
    let chore_id = parse_id(id)?;
    let loc_id = parse_id(lid)?;
    let row = first(
        &db,
        "SELECT l.id FROM chore_locations l JOIN chores c ON c.id = l.chore_id WHERE l.id = ?1 AND l.chore_id = ?2 AND c.circle_id = ?3",
        &[json!(loc_id), json!(chore_id), json!(user.circle_id)],
    )
    .await?;
    if row.is_none() {
        return Err(ApiError::not_found("Location reminder not found"));
    }
    execute(&db, "DELETE FROM chore_locations WHERE id = ?1", &[json!(loc_id)]).await?;
    ok_json(json!({}))
}

/// POST /api/v1/locations/evaluate — return location reminders near a point.
pub async fn evaluate_locations(mut req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "chores:read").await?;
    let body = body_json(&mut req).await?;
    let lat = body.get("latitude").and_then(|v| v.as_f64());
    let lng = body.get("longitude").and_then(|v| v.as_f64());
    let (Some(lat), Some(lng)) = (lat, lng) else {
        return Err(ApiError::bad_request("Invalid request: latitude and longitude are required"));
    };
    let rows = query(
        &db,
        "SELECT l.*, c.name AS chore_name, c.next_due_date AS chore_due_date FROM chore_locations l JOIN chores c ON c.id = l.chore_id WHERE l.is_active = 1 AND c.is_active = 1 AND l.circle_id = ?1",
        &[json!(user.circle_id)],
    )
    .await?;
    let mut matches: Vec<(f64, Value)> = Vec::new();
    for row in &rows {
        let llat = row.get("latitude").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let llng = row.get("longitude").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let dist = haversine_m(lat, lng, llat, llng);
        let radius = db::i64_of(row, "radius_m") as f64;
        if dist <= radius {
            let item = json!({
                "locationId": db::i64_of(row, "id"),
                "choreId": db::i64_of(row, "chore_id"),
                "choreName": db::str_of(row, "chore_name"),
                "choreDueDate": row.get("chore_due_date").cloned().unwrap_or(Value::Null),
                "name": db::str_of(row, "name"),
                "distanceMeters": (dist * 10.0).round() / 10.0,
                "radiusMeters": db::i64_of(row, "radius_m"),
                "triggerOnArrive": db::bool_of(row, "trigger_on_arrive"),
                "triggerOnLeave": db::bool_of(row, "trigger_on_leave"),
            });
            matches.push((dist, item));
        }
    }
    matches.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let out: Vec<Value> = matches.into_iter().map(|(_, v)| v).collect();
    ok_json(json!({ "res": out }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haversine_distance_is_reasonable() {
        // London to Paris is about 343 km.
        let d = haversine_m(51.5074, -0.1278, 48.8566, 2.3522);
        assert!(d > 330_000.0 && d < 360_000.0, "distance was {d}");
        assert_eq!(haversine_m(10.0, 20.0, 10.0, 20.0), 0.0);
    }

    #[test]
    fn strips_code_fence() {
        assert_eq!(strip_code_fence("```json\n[{\"name\":\"a\"}]\n```"), "[{\"name\":\"a\"}]");
    }

    #[test]
    fn normalizes_suggestions() {
        let v = json!({"suggestions": [{"title": "Do it", "priority": 2}, "Plain"]});
        let out = normalize_suggestions(&v);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["name"], "Do it");
        assert_eq!(out[1]["name"], "Plain");
    }
}
