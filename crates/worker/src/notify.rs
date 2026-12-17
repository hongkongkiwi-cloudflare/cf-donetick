// Notification planning, delivery, digest generation, outgoing webhook events,
// and realtime event publishing.
use crate::bridge;
use crate::db::{self, execute, first, now_iso, query};
use crate::error::ApiResult;
use crate::httpc;
use chrono::{Datelike, TimeZone, Timelike};
use serde_json::{json, Value};
use worker::*;

pub const PLATFORM_NONE: i64 = 0;
pub const PLATFORM_TELEGRAM: i64 = 1;
pub const PLATFORM_PUSHOVER: i64 = 2;
pub const PLATFORM_WEBHOOK: i64 = 3;
pub const PLATFORM_DISCORD: i64 = 4;
pub const PLATFORM_FCM: i64 = 5;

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

fn env_i64(env: &Env, name: &str, default: i64) -> i64 {
    env_str(env, name).trim().parse::<i64>().unwrap_or(default)
}

// ---------------------------------------------------------------------------
// Webhook URL validation (SSRF policy, syntax checks)
// ---------------------------------------------------------------------------

fn blocked_port(port: u16) -> bool {
    matches!(
        port,
        22 | 23 | 25 | 110 | 135 | 137 | 139 | 143 | 445 | 465 | 587 | 1433 | 2375 | 2376
            | 3306 | 5432 | 5984 | 6379 | 9200 | 11211 | 27017
    )
}

/// Validate a user-supplied webhook URL. Mirrors the policy checks that do not
/// need DNS resolution.
pub fn validate_webhook_url(raw_url: &str, require_https: bool, block_private: bool) -> Result<String, String> {
    let raw = raw_url.trim();
    if raw.is_empty() {
        return Err("invalid webhook URL: URL is empty".into());
    }
    if raw.len() > 2048 {
        return Err("invalid webhook URL: URL is longer than 2048 characters".into());
    }
    let (scheme, rest) = raw.split_once("://").ok_or("invalid webhook URL: missing scheme")?;
    let scheme = scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("invalid webhook URL: scheme \"{scheme}\" is not supported, use http or https"));
    }
    if require_https && scheme != "https" {
        return Err("invalid webhook URL: only https:// URLs are allowed".into());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err("invalid webhook URL: credentials in the URL are not allowed".into());
    }
    let (host_raw, port_raw) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, Some(p)),
        _ => (authority, None),
    };
    let host = host_raw.trim_matches(['[', ']']).to_lowercase();
    if host.is_empty() {
        return Err("invalid webhook URL: URL has no host".into());
    }
    if let Some(p) = port_raw {
        let port: u16 = p.parse().map_err(|_| format!("invalid webhook URL: port \"{p}\" is not valid"))?;
        if port == 0 || blocked_port(port) {
            return Err(format!("invalid webhook URL: port {port} is not allowed"));
        }
    }
    if block_private || !block_private {
        // Reject cloud metadata and loopback literals regardless of policy.
        let bare = host.trim_start_matches("[").trim_end_matches("]");
        let blocked_host = bare == "localhost"
            || bare == "::1"
            || bare == "0.0.0.0"
            || bare == "fd00:ec2::254"
            || bare == "169.254.169.254"
            || bare.starts_with("127.");
        if blocked_host {
            return Err(format!("webhook URL points to a blocked address: {host}"));
        }
        if block_private {
            let private = bare.starts_with("10.")
                || bare.starts_with("192.168.")
                || bare.starts_with("172.16.")
                || bare.starts_with("172.17.")
                || bare.starts_with("172.18.")
                || bare.starts_with("172.19.")
                || bare.starts_with("172.2")
                || bare.starts_with("172.30.")
                || bare.starts_with("172.31.")
                || bare.starts_with("169.254.")
                || bare == "::1";
            if private {
                return Err(format!("webhook URL points to a blocked address: {host}"));
            }
        }
    }
    Ok(raw.to_string())
}

pub fn validate_discord_webhook_url(raw_url: &str) -> Result<(), String> {
    let raw = raw_url.trim();
    let checked = validate_webhook_url(raw, true, true)?;
    let lower = checked.to_lowercase();
    let host = lower
        .split("://")
        .nth(1)
        .and_then(|r| r.split(['/', '?']).next())
        .unwrap_or("");
    let allowed = ["discord.com", "discordapp.com", "ptb.discord.com", "canary.discord.com"];
    if !allowed.contains(&host) {
        return Err("invalid webhook URL: expected a discord.com webhook URL".into());
    }
    if !lower.contains("/api/webhooks/") {
        return Err("invalid webhook URL: expected a Discord webhook URL under /api/webhooks/".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Realtime event publishing (D1-backed, consumed by SSE handler)
// ---------------------------------------------------------------------------

pub async fn publish_event(env: &Env, db: &D1Database, circle_id: i64, event_type: &str, data: &Value) -> ApiResult<()> {
    let now = now_iso();
    let event = json!({
        "type": event_type,
        "timestamp": now,
        "circleId": circle_id,
        "data": data,
    });
    let _ = execute(
        db,
        "INSERT INTO realtime_events (circle_id, event_type, payload, created_at) VALUES (?1, ?2, ?3, ?4)",
        &[json!(circle_id), json!(event_type), json!(event.to_string()), json!(now)],
    )
    .await;
    crate::realtime_do::publish_to_hub(env, circle_id, &event).await;
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = execute(db, "DELETE FROM realtime_events WHERE created_at < ?1", &[json!(cutoff)]).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Outgoing webhook events (circle webhooks)
// ---------------------------------------------------------------------------

fn host_key(url: &str) -> String {
    let after = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = after.split(['/', '?', '#']).next().unwrap_or(after);
    host.to_lowercase()
}

async fn throttle_allow(db: &D1Database, url: &str, per_minute: i64) -> bool {
    if per_minute <= 0 {
        return true;
    }
    let now = chrono::Utc::now().timestamp();
    let key = format!("webhook_host:{}", host_key(url));
    let row = first(db, "SELECT * FROM rate_limits WHERE key = ?1", &[json!(key)])
        .await
        .ok()
        .flatten();
    let (window_start, count) = match row {
        Some(r) => (db::i64_of(&r, "window_start"), db::i64_of(&r, "count")),
        None => (0, 0),
    };
    let (window_start, count) = if now - window_start >= 60 { (now, 0) } else { (window_start, count) };
    if count >= per_minute {
        return false;
    }
    let _ = execute(
        db,
        "INSERT INTO rate_limits (key, window_start, count) VALUES (?1, ?2, ?3) ON CONFLICT(key) DO UPDATE SET window_start = excluded.window_start, count = excluded.count",
        &[json!(key), json!(window_start), json!(count + 1)],
    )
    .await;
    true
}

/// Send a signed webhook event to a circle webhook URL. Failures are logged,
/// never returned to the caller.
pub async fn dispatch_webhook(env: &Env, db: &D1Database, url: &str, event_type: &str, data: &Value) {
    let require_https = bridge::env_flag(env, "WEBHOOK_REQUIRE_HTTPS", false);
    let block_private = bridge::env_flag(env, "WEBHOOK_BLOCK_PRIVATE_NETWORKS", false);
    if validate_webhook_url(url, require_https, block_private).is_err() {
        return;
    }
    let rate_limit = env_i64(env, "WEBHOOK_RATE_LIMIT_PER_MINUTE", 60);
    if !throttle_allow(db, url, rate_limit).await {
        return;
    }
    let now = chrono::Utc::now();
    let payload = json!({
        "type": event_type,
        "timestamp": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "data": data,
    });
    let body = payload.to_string();
    let delivery_id = crate::auth::random_hex(16);
    let mut headers = vec![
        ("User-Agent".to_string(), "Donetick-Webhook/1".to_string()),
        ("X-Donetick-Event".to_string(), event_type.to_string()),
        ("X-Donetick-Delivery".to_string(), delivery_id),
    ];
    let secret = env_secret(env, "WEBHOOK_SIGNING_SECRET");
    if !secret.is_empty() {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let ts = now.timestamp().to_string();
        if let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) {
            mac.update(ts.as_bytes());
            mac.update(b".");
            mac.update(body.as_bytes());
            let sig = hex::encode(mac.finalize().into_bytes());
            headers.push(("X-Donetick-Timestamp".to_string(), ts.clone()));
            headers.push(("X-Donetick-Signature".to_string(), format!("t={ts},v1={sig}")));
        }
    }
    match httpc::post_json(url, headers, &payload).await {
        Ok(r) if r.status < 400 => {}
        _ => {
            console_debug!("webhook delivery failed for {}", event_type);
        }
    }
}

async fn circle_webhook_url(db: &D1Database, circle_id: i64) -> Option<String> {
    let row = first(db, "SELECT webhook_url FROM circles WHERE id = ?1", &[json!(circle_id)])
        .await
        .ok()
        .flatten()?;
    let url = db::opt_str(&row, "webhook_url")?;
    if url.is_empty() {
        None
    } else {
        Some(url)
    }
}

/// True when the chore lives in a private project (circle-wide events suppressed).
async fn chore_hidden(db: &D1Database, chore: &Value) -> bool {
    if let Some(pid) = db::opt_i64(chore, "project_id") {
        if let Some(p) = first(db, "SELECT is_private FROM projects WHERE id = ?1", &[json!(pid)])
            .await
            .ok()
            .flatten()
        {
            if db::bool_of(&p, "is_private") {
                return true;
            }
        }
    }
    db::bool_of(chore, "is_private")
}

/// Publish a chore lifecycle webhook event and realtime event.
pub async fn chore_event(env: &Env, db: &D1Database, event_type: &str, chore: &Value, actor: &crate::auth::CurrentUser, note: Option<&str>) {
    let circle_id = db::i64_of(chore, "circle_id");
    let actor_json = json!({
        "id": actor.id,
        "username": actor.username,
        "displayName": actor.display_name,
    });
    let chore_json = json!({
        "id": db::i64_of(chore, "id"),
        "name": db::str_of(chore, "name"),
        "frequencyType": db::str_of(chore, "frequency_type"),
        "nextDueDate": chore.get("next_due_date").cloned().unwrap_or(Value::Null),
        "assignedTo": chore.get("assigned_to").cloned().unwrap_or(Value::Null),
        "circleId": circle_id,
        "status": db::i64_of(chore, "status"),
        "priority": db::i64_of(chore, "priority"),
        "isActive": db::bool_of(chore, "is_active"),
    });
    let data = json!({
        "chore": chore_json,
        "user": actor_json,
        "note": note,
        "username": actor.username,
        "display_name": actor.display_name,
    });
    let _ = publish_event(env, db, circle_id, event_type, &data).await;
    if !chore_hidden(db, chore).await {
        if let Some(url) = circle_webhook_url(db, circle_id).await {
            dispatch_webhook(env, db, &url, event_type, &data).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Notification preferences and planning
// ---------------------------------------------------------------------------

fn pref_key_for_event(event_type: &str) -> &'static str {
    match event_type {
        "on_assignment" => "assignment",
        "on_pending_approval" => "pendingApproval",
        "on_redemption_request" => "redemption",
        "pre_due" => "preDue",
        "due" => "dueDate",
        "overdue" => "nagging",
        "daily_digest" | "weekly_digest" => "digest",
        _ => "",
    }
}

fn profile_defaults(profile: &str) -> &'static [(&'static str, bool)] {
    const BASE: &[(&str, bool)] = &[
        ("dueDate", true),
        ("completion", true),
        ("nagging", false),
        ("preDue", true),
        ("digest", true),
        ("assignment", true),
        ("pendingApproval", true),
        ("redemption", true),
    ];
    let _ = profile;
    BASE
}

fn event_allowed(pref_row: Option<&Value>, event_type: &str) -> bool {
    let key = pref_key_for_event(event_type);
    if key.is_empty() {
        return true;
    }
    match pref_row {
        None => true,
        Some(row) => {
            let profile = db::str_of(row, "profile");
            let overrides: Value = row
                .get("overrides")
                .and_then(|v| v.as_str())
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_else(|| json!({}));
            if let Some(v) = overrides.get(key).and_then(|v| v.as_bool()) {
                return v;
            }
            let default = profile_defaults(&profile)
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| *v)
                .unwrap_or(true);
            match profile {
                "quiet" | "custom" => false,
                "just_in_time" => matches!(key, "dueDate" | "assignment" | "pendingApproval" | "redemption"),
                "planner" | "persistent" => true,
                _ => default,
            }
        }
    }
}

pub async fn pref_allows_user(db: &D1Database, user_id: i64, event_type: &str) -> bool {
    let row = first(
        db,
        "SELECT * FROM user_notification_preferences WHERE user_id = ?1",
        &[json!(user_id)],
    )
    .await
    .ok()
    .flatten();
    event_allowed(row.as_ref(), event_type)
}

struct Member {
    user_id: i64,
    display_name: String,
    username: String,
    is_active: bool,
    is_manager: bool,
    notification_type: i64,
    target_id: String,
}

async fn circle_members(db: &D1Database, circle_id: i64) -> Vec<Member> {
    let sql = "SELECT uc.user_id, uc.role, uc.is_active, u.display_name, u.username, \
        COALESCE(t.type, 0) AS notification_type, COALESCE(t.target_id, '') AS target_id \
        FROM user_circles uc JOIN users u ON u.id = uc.user_id \
        LEFT JOIN user_notification_targets t ON t.user_id = uc.user_id \
        WHERE uc.circle_id = ?1";
    let rows = query(db, sql, &[json!(circle_id)]).await.unwrap_or_default();
    rows.iter()
        .map(|r| Member {
            user_id: db::i64_of(r, "user_id"),
            display_name: db::str_of(r, "display_name").to_string(),
            username: db::str_of(r, "username").to_string(),
            is_active: db::bool_of(r, "is_active"),
            is_manager: matches!(db::str_of(r, "role"), "admin" | "manager"),
            notification_type: db::i64_of(r, "notification_type"),
            target_id: db::str_of(r, "target_id").to_string(),
        })
        .collect()
}

async fn can_receive_chore(db: &D1Database, chore: &Value, user_id: i64) -> bool {
    if db::bool_of(chore, "is_private") {
        let owner = db::i64_of(chore, "created_by");
        let assigned = db::opt_i64(chore, "assigned_to");
        if user_id != owner && assigned != Some(user_id) {
            return false;
        }
    }
    if let Some(pid) = db::opt_i64(chore, "project_id") {
        if let Some(p) = first(db, "SELECT * FROM projects WHERE id = ?1", &[json!(pid)]).await.ok().flatten() {
            if db::bool_of(&p, "is_private") {
                if db::i64_of(&p, "created_by") == user_id {
                    return true;
                }
                let shared = db::bool_of(&p, "shared_with_members");
                if !shared {
                    return false;
                }
                let m = first(
                    db,
                    "SELECT 1 AS x FROM project_members WHERE project_id = ?1 AND user_id = ?2",
                    &[json!(pid), json!(user_id)],
                )
                .await
                .ok()
                .flatten();
                return m.is_some();
            }
        }
    }
    true
}

/// Plan reminders, assignment and approval notifications for a chore.
/// `previous_assignee` is None for creation.
pub async fn plan_chore_notifications(
    db: &D1Database,
    chore_id: i64,
    circle_id: i64,
    actor_id: i64,
    previous_assignee: Option<i64>,
) -> ApiResult<()> {
    let Some(chore) = first(
        db,
        "SELECT * FROM chores WHERE id = ?1 AND circle_id = ?2",
        &[json!(chore_id), json!(circle_id)],
    )
    .await?
    else {
        return Ok(());
    };
    let members = circle_members(db, circle_id).await;

    // Remove unsent reminders (due/pre_due/overdue) and stale pending events.
    let _ = execute(
        db,
        "DELETE FROM notifications WHERE chore_id = ?1 AND is_sent = 0 AND (raw_event IS NULL OR raw_event LIKE '%\"pre_due\"%' OR raw_event LIKE '%\"due\"%' OR raw_event LIKE '%\"overdue\"%')",
        &[json!(chore_id)],
    )
    .await;

    let is_active = db::bool_of(&chore, "is_active");
    let notification_on = db::bool_of(&chore, "notification");
    let freq_type = db::str_of(&chore, "frequency_type").to_string();
    let assigned_to = db::opt_i64(&chore, "assigned_to");
    let status = db::i64_of(&chore, "status");
    let next_due = db::opt_str(&chore, "next_due_date").map(|s| s.to_string());
    let name = db::str_of(&chore, "name").to_string();
    let now = chrono::Utc::now();

    // Assignment notification (only when the assignee changed and is not the actor).
    if is_active {
        if let Some(assignee) = assigned_to {
            let changed = previous_assignee != Some(assignee);
            if changed && actor_id != assignee && assignee > 0 {
                if let Some(recipient) = members.iter().find(|m| m.user_id == assignee && m.is_active) {
                    if can_receive_chore(db, &chore, assignee).await
                        && pref_allows_user(db, assignee, "on_assignment").await
                    {
                        let text = format!("Assigned to you: {}", name);
                        let raw = json!({
                            "id": chore_id,
                            "type": "on_assignment",
                            "name": name,
                            "due_date": next_due,
                            "assignee": recipient.display_name,
                            "assignee_username": recipient.username,
                            "payload": {
                                "title": "Task assigned to you",
                                "body": name,
                                "data": {"choreId": chore_id.to_string(), "type": "on_assignment"},
                            },
                        })
                        .to_string();
                        let device_tokens = query(
                            db,
                            "SELECT token FROM user_device_tokens WHERE user_id = ?1 AND is_active = 1",
                            &[json!(assignee)],
                        )
                        .await?;
                        let mut count = 0usize;
                        for t in &device_tokens {
                            let token = db::str_of(t, "token");
                            if token.is_empty() {
                                continue;
                            }
                            count += 1;
                            let _ = execute(
                                db,
                                "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at, raw_event) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?7,?8)",
                                &[json!(chore_id), json!(circle_id), json!(assignee), json!(token), json!(text), json!(PLATFORM_FCM), json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)), json!(raw)],
                            )
                            .await;
                        }
                        if recipient.notification_type != PLATFORM_NONE
                            && !recipient.target_id.is_empty()
                            && (recipient.notification_type != PLATFORM_FCM || count == 0)
                        {
                            let _ = execute(
                                db,
                                "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at, raw_event) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?7,?8)",
                                &[json!(chore_id), json!(circle_id), json!(assignee), json!(recipient.target_id), json!(text), json!(recipient.notification_type), json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)), json!(raw)],
                            )
                            .await;
                        }
                    }
                }
            }
        }
    }

    // Pending approval notification to circle managers/admins.
    if status == 3 && is_active {
        for m in members.iter().filter(|m| m.is_active && m.is_manager) {
            if !can_receive_chore(db, &chore, m.user_id).await
                || !pref_allows_user(db, m.user_id, "on_pending_approval").await
            {
                continue;
            }
            let text = format!("{} is waiting for approval", name);
            let raw = json!({
                "id": chore_id,
                "type": "on_pending_approval",
                "name": name,
                "payload": {"title": "Task pending approval", "body": name},
            })
            .to_string();
            if m.notification_type != PLATFORM_NONE && !m.target_id.is_empty() {
                let _ = execute(
                    db,
                    "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at, raw_event) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?7,?8)",
                    &[json!(chore_id), json!(circle_id), json!(m.user_id), json!(m.target_id), json!(text), json!(m.notification_type), json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)), json!(raw)],
                )
                .await;
            }
        }
    }

    // Due-date reminders from notification templates.
    if !notification_on || freq_type == "trigger" {
        return Ok(());
    }
    let Some(due_str) = next_due else {
        return Ok(());
    };
    let Some(due_dt) = db::parse_iso(&due_str) else {
        return Ok(());
    };
    let templates: Vec<Value> = chore
        .get("notification_meta_v2")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("templates").and_then(|t| t.as_array()).cloned())
        .unwrap_or_default();
    if templates.is_empty() {
        return Ok(());
    }

    let assignee_member = assigned_to.and_then(|a| members.iter().find(|m| m.user_id == a && m.is_active));
    let recipients: Vec<&Member> = if let Some(m) = assignee_member {
        if can_receive_chore(db, &chore, m.user_id).await {
            vec![m]
        } else {
            vec![]
        }
    } else if assigned_to.is_none() {
        // Chore assigned to anyone: notify every notifiable active member.
        let mut out = Vec::new();
        for m in members.iter().filter(|m| m.is_active && m.notification_type != PLATFORM_NONE && !m.target_id.is_empty()) {
            if can_receive_chore(db, &chore, m.user_id).await {
                out.push(m);
            }
        }
        out
    } else {
        vec![]
    };

    for recipient in recipients {
        for tpl in &templates {
            let value = tpl.get("value").and_then(|v| v.as_i64()).unwrap_or(0);
            let unit = tpl.get("unit").and_then(|v| v.as_str()).unwrap_or("m");
            let minutes = match unit {
                "h" => value * 60,
                "d" => value * 24 * 60,
                _ => value,
            };
            let scheduled = due_dt + chrono::Duration::minutes(minutes);
            if scheduled <= now {
                continue;
            }
            let event_type = if value < 0 {
                "pre_due"
            } else if value == 0 {
                "due"
            } else {
                "overdue"
            };
            if !pref_allows_user(db, recipient.user_id, event_type).await {
                continue;
            }
            let text = if let Some(a) = assignee_member {
                format!("Reminder: {} is due today and assigned to {}.", name, a.display_name)
            } else {
                format!("Reminder: {} is due today and can be completed by anyone.", name)
            };
            let raw = json!({
                "id": chore_id,
                "type": event_type,
                "name": name,
                "due_date": due_str,
                "assignee": assignee_member.map(|a| a.display_name.clone()).unwrap_or_default(),
                "assignee_username": assignee_member.map(|a| a.username.clone()).unwrap_or_default(),
                "payload": {
                    "title": "Task reminder",
                    "body": text,
                    "data": {"choreId": chore_id.to_string(), "type": event_type},
                },
            })
            .to_string();
            let _ = execute(
                db,
                "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at, raw_event) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?8,?9)",
                &[
                    json!(chore_id),
                    json!(circle_id),
                    json!(recipient.user_id),
                    json!(recipient.target_id),
                    json!(text),
                    json!(recipient.notification_type),
                    json!(scheduled.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                    json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                    json!(raw),
                ],
            )
            .await;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Notification delivery
// ---------------------------------------------------------------------------

fn parse_raw_event(row: &Value) -> Value {
    row.get("raw_event")
        .and_then(|v| v.as_str())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null)
}

fn payload_from_event(raw: &Value, fallback_text: &str) -> (String, String, Value) {
    if let Some(p) = raw.get("payload") {
        let title = p.get("title").and_then(|v| v.as_str()).unwrap_or("Donetick").to_string();
        let body = p.get("body").and_then(|v| v.as_str()).unwrap_or(fallback_text).to_string();
        let data = p.get("data").cloned().unwrap_or_else(|| json!({}));
        if !body.is_empty() {
            return (title, body, data);
        }
    }
    ("Donetick".to_string(), fallback_text.to_string(), json!({}))
}

async fn fcm_access_token(env: &Env) -> Option<(String, String)> {
    let sa_text = env_secret(env, "FCM_SERVICE_ACCOUNT");
    if sa_text.is_empty() {
        return None;
    }
    let sa: Value = serde_json::from_str(&sa_text).ok()?;
    let client_email = sa.get("client_email")?.as_str()?.to_string();
    let private_key = sa.get("private_key")?.as_str()?.to_string();
    let project_id = env_str(env, "FCM_PROJECT_ID");
    let project_id = if project_id.is_empty() {
        sa.get("project_id").and_then(|v| v.as_str()).unwrap_or("").to_string()
    } else {
        project_id
    };
    if project_id.is_empty() {
        return None;
    }
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "iss": client_email,
        "scope": "https://www.googleapis.com/auth/firebase.messaging",
        "aud": "https://oauth2.googleapis.com/token",
        "iat": now,
        "exp": now + 3600,
    });
    let assertion = crate::jwt::encode_rs256(&claims, &private_key).ok()?;
    let resp = httpc::post_form(
        "https://oauth2.googleapis.com/token",
        vec![],
        &[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", &assertion),
        ],
    )
    .await
    .ok()?;
    let token = resp.body.get("access_token")?.as_str()?.to_string();
    Some((token, project_id))
}

async fn send_fcm(env: &Env, token: &str, title: &str, body: &str, data: &Value) -> bool {
    let Some((access, project)) = fcm_access_token(env).await else {
        return false;
    };
    let data_obj: serde_json::Map<String, Value> = data
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        Value::String(match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        }),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let message = json!({
        "message": {
            "token": token,
            "notification": {"title": title, "body": body},
            "data": data_obj,
            "android": {"notification": {"channel_id": "donetick_notifications"}},
            "apns": {"payload": {"aps": {"alert": {"title": title, "body": body}, "badge": 1, "sound": "default"}}},
        }
    });
    let url = format!("https://fcm.googleapis.com/v1/projects/{project}/messages:send");
    match httpc::post_json(&url, vec![("Authorization".into(), format!("Bearer {access}"))], &message).await {
        Ok(r) => (200..300).contains(&r.status),
        Err(_) => false,
    }
}

async fn send_apns(env: &Env, token: &str, title: &str, body: &str, data: &Value) -> bool {
    let key_id = env_secret(env, "APNS_KEY_ID");
    let team_id = env_secret(env, "APNS_TEAM_ID");
    let private_key = env_secret(env, "APNS_PRIVATE_KEY");
    let topic = env_secret(env, "APNS_BUNDLE_ID");
    if key_id.is_empty() || team_id.is_empty() || private_key.is_empty() || topic.is_empty() || token.is_empty() {
        return false;
    }
    let now = chrono::Utc::now().timestamp();
    let claims = json!({ "iss": team_id, "iat": now });
    let Ok(jwt) = crate::jwt::encode_es256(&claims, &key_id, &private_key) else {
        return false;
    };
    let host = if bridge::env_flag(env, "APNS_USE_SANDBOX", false) {
        "api.sandbox.push.apple.com"
    } else {
        "api.push.apple.com"
    };
    let url = format!("https://{host}/3/device/{token}");
    let payload = json!({
        "aps": {"alert": {"title": title, "body": body}, "badge": 1, "sound": "default"},
        "data": data,
    });
    let headers = vec![
        ("authorization".to_string(), format!("bearer {jwt}")),
        ("apns-topic".to_string(), topic),
        ("apns-push-type".to_string(), "alert".to_string()),
        ("apns-priority".to_string(), "10".to_string()),
    ];
    match httpc::post_json(&url, headers, &payload).await {
        Ok(r) => (200..300).contains(&r.status),
        Err(_) => false,
    }
}

async fn try_bridge_send(
    env: &Env,
    db: &D1Database,
    notification: &Value,
    title: &str,
    body: &str,
    data: &Value,
) -> Option<bool> {
    let client = bridge::active_client(env, db).await.ok().flatten()?;
    let user_id = db::i64_of(notification, "user_id");
    let target = db::str_of(notification, "target_id").to_string();
    let dev = first(
        db,
        "SELECT bridge_device_id FROM user_device_tokens WHERE user_id = ?1 AND token = ?2 AND is_active = 1",
        &[json!(user_id), json!(target)],
    )
    .await
    .ok()
    .flatten();
    let Some(dev_id) = dev.and_then(|d| db::opt_str(&d, "bridge_device_id")) else {
        return Some(false);
    };
    if dev_id.is_empty() {
        return Some(false);
    }
    let id = db::i64_of(notification, "id");
    let scheduled = db::str_of(notification, "scheduled_for").to_string();
    let key = bridge::idempotency_key(&["core_notification", &id.to_string(), &scheduled]);
    match client
        .send_notification(&key, vec![(dev_id, target.clone())], title, body, data.clone())
        .await
    {
        Ok(resp) => {
            let mut ok = true;
            if let Some(results) = resp.get("results").and_then(|r| r.as_array()) {
                for r in results {
                    let status = r.get("status").and_then(|s| s.as_str()).unwrap_or("");
                    if status != "sent" {
                        ok = false;
                    }
                    if status == "invalid_token" {
                        let _ = execute(
                            db,
                            "UPDATE user_device_tokens SET is_active = 0 WHERE user_id = ?1 AND token = ?2",
                            &[json!(user_id), json!(target)],
                        )
                        .await;
                    }
                }
            }
            Some(ok)
        }
        Err(_) => Some(false),
    }
}

async fn deliver_one(env: &Env, db: &D1Database, notification: &Value) -> bool {
    let platform = db::i64_of(notification, "type");
    let target = db::str_of(notification, "target_id").to_string();
    let text = db::str_of(notification, "text").to_string();
    let raw = parse_raw_event(notification);
    match platform {
        PLATFORM_TELEGRAM => {
            let token = env_secret(env, "TELEGRAM_BOT_TOKEN");
            if token.is_empty() || target.is_empty() {
                return true;
            }
            let url = format!("https://api.telegram.org/bot{token}/sendMessage");
            let body = json!({"chat_id": target, "text": text, "parse_mode": "Markdown"});
            matches!(httpc::post_json(&url, vec![], &body).await, Ok(r) if r.status < 400)
        }
        PLATFORM_PUSHOVER => {
            let token = env_secret(env, "PUSHOVER_APP_TOKEN");
            if token.is_empty() || target.is_empty() {
                return true;
            }
            let resp = httpc::post_form(
                "https://api.pushover.net/1/messages.json",
                vec![],
                &[("token", &token), ("user", &target), ("title", "Donetick"), ("message", &text)],
            )
            .await;
            matches!(resp, Ok(r) if r.status < 400)
        }
        PLATFORM_DISCORD => {
            if validate_discord_webhook_url(&target).is_err() {
                return false;
            }
            let body = json!({"content": text});
            matches!(httpc::post_json(&target, vec![], &body).await, Ok(r) if r.status < 400)
        }
        PLATFORM_FCM => {
            let (title, body, data) = payload_from_event(&raw, &text);
            if let Some(result) = try_bridge_send(env, db, notification, &title, &body, &data).await {
                return result;
            }
            let platform = first(
                db,
                "SELECT platform FROM user_device_tokens WHERE user_id = ?1 AND token = ?2 AND is_active = 1",
                &[json!(db::i64_of(notification, "user_id")), json!(target)],
            )
            .await
            .ok()
            .flatten()
            .map(|r| db::str_of(&r, "platform").to_lowercase())
            .unwrap_or_default();
            if platform.starts_with("ios") || platform == "apple" {
                if send_apns(env, &target, &title, &body, &data).await {
                    return true;
                }
            }
            let service_account = env_secret(env, "FCM_SERVICE_ACCOUNT");
            if service_account.is_empty() || target.is_empty() {
                return true;
            }
            send_fcm(env, &target, &title, &body, &data).await
        }
        _ => true,
    }
}

fn queue_binding(env: &Env) -> Option<Queue> {
    env.queue("NOTIFY_QUEUE").ok()
}

/// Enqueue a notification id for asynchronous delivery. Returns false when no
/// queue binding is configured.
pub async fn enqueue_notification(env: &Env, id: i64) -> bool {
    let Some(queue) = queue_binding(env) else {
        return false;
    };
    queue.send(json!({ "kind": "notification", "id": id })).await.is_ok()
}

/// Enqueue a failed webhook delivery for a retry attempt.
pub async fn enqueue_webhook(env: &Env, delivery_id: i64) -> bool {
    let Some(queue) = queue_binding(env) else {
        return false;
    };
    queue.send(json!({ "kind": "webhook", "id": delivery_id })).await.is_ok()
}

async fn deliver_notification_row(env: &Env, db: &D1Database, n: &Value) -> bool {
    let id = db::i64_of(n, "id");
    let user_id = db::i64_of(n, "user_id");
    let raw = parse_raw_event(n);
    let event_type = raw.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !event_type.is_empty() && !pref_allows_user(db, user_id, &event_type).await {
        let _ = execute(db, "UPDATE notifications SET is_sent = 1 WHERE id = ?1", &[json!(id)]).await;
        return true;
    }
    let ok = deliver_one(env, db, n).await;
    if !ok {
        return false;
    }
    if let Some(url) = db::opt_str(n, "webhook_url") {
        if !url.is_empty() && !raw.is_null() {
            dispatch_webhook(env, db, &url, "task.reminder", &raw).await;
        }
    }
    let _ = execute(db, "UPDATE notifications SET is_sent = 1 WHERE id = ?1", &[json!(id)]).await;
    true
}

/// Deliver pending notifications whose scheduled time has come.
pub async fn deliver_pending(env: &Env, db: &D1Database) -> ApiResult<()> {
    let now = chrono::Utc::now();
    let now_s = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let start_s = (now - chrono::Duration::minutes(15)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows = query(
        db,
        "SELECT n.*, CASE WHEN n.chore_id < 0 THEN NULL WHEN p.is_private = 1 THEN NULL ELSE c.webhook_url END AS webhook_url \
         FROM notifications n LEFT JOIN circles c ON c.id = n.circle_id \
         LEFT JOIN chores ch ON ch.id = n.chore_id LEFT JOIN projects p ON p.id = ch.project_id \
         WHERE n.is_sent = 0 AND n.scheduled_for <= ?1 AND n.scheduled_for > ?2 ORDER BY n.id LIMIT 200",
        &[json!(now_s), json!(start_s)],
    )
    .await?;

    let use_queue = queue_binding(env).is_some();
    for n in &rows {
        let id = db::i64_of(n, "id");
        if use_queue && enqueue_notification(env, id).await {
            // 2 = queued for delivery; the queue consumer marks 1 on success.
            let _ = execute(
                db,
                "UPDATE notifications SET is_sent = 2 WHERE id = ?1 AND is_sent = 0",
                &[json!(id)],
            )
            .await;
            continue;
        }
        let _ = deliver_notification_row(env, db, n).await;
    }
    Ok(())
}

/// Queue consumer entry point: deliver notification ids and retry failed webhooks.
pub async fn process_queue_batch(env: Env, batch: MessageBatch<Value>) {
    let Ok(db) = db::database(&env) else {
        batch.retry_all();
        return;
    };
    let Ok(messages) = batch.messages() else {
        return;
    };
    for msg in messages {
        let body = msg.body().clone();
        let kind = body.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "notification" => {
                let id = body.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                if id == 0 {
                    msg.ack();
                    continue;
                }
                let row = first(
                    &db,
                    "SELECT n.*, CASE WHEN n.chore_id < 0 THEN NULL WHEN p.is_private = 1 THEN NULL ELSE c.webhook_url END AS webhook_url \
                     FROM notifications n LEFT JOIN circles c ON c.id = n.circle_id \
                     LEFT JOIN chores ch ON ch.id = n.chore_id LEFT JOIN projects p ON p.id = ch.project_id \
                     WHERE n.id = ?1",
                    &[json!(id)],
                )
                .await
                .ok()
                .flatten();
                let Some(row) = row else {
                    msg.ack();
                    continue;
                };
                if db::i64_of(&row, "is_sent") == 1 {
                    msg.ack();
                    continue;
                }
                if deliver_notification_row(&env, &db, &row).await {
                    msg.ack();
                } else {
                    let _ = execute(&db, "UPDATE notifications SET is_sent = 0 WHERE id = ?1", &[json!(id)]).await;
                    if msg.attempts() < 3 {
                        msg.retry();
                    } else {
                        msg.ack();
                    }
                }
            }
            "webhook" => {
                let id = body.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                let ok = crate::routes::extras::process_webhook_retry(&env, &db, id).await;
                if ok {
                    msg.ack();
                } else if msg.attempts() < 3 {
                    msg.retry();
                } else {
                    msg.ack();
                }
            }
            _ => msg.ack(),
        }
    }
}

// ---------------------------------------------------------------------------
// Digest generation
// ---------------------------------------------------------------------------

fn pluralize(word: &str, count: usize) -> String {
    if count == 1 {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

fn summarize_names(names: &[String]) -> String {
    if names.len() <= 3 {
        return names.join(", ");
    }
    format!("{}, +{} more", names[..3].join(", "), names.len() - 3)
}

pub async fn generate_due_digests(env: &Env, db: &D1Database) -> ApiResult<usize> {
    let _ = env;
    let now = chrono::Utc::now();
    let prefs = query(
        db,
        "SELECT p.*, u.timezone FROM user_notification_preferences p JOIN users u ON u.id = p.user_id",
        &[],
    )
    .await?;
    let mut sent = 0usize;
    for pref in &prefs {
        let user_id = db::i64_of(pref, "user_id");
        let tz_name = db::str_of(pref, "timezone").to_string();
        let tz: chrono_tz::Tz = tz_name.parse().unwrap_or(chrono_tz::Tz::UTC);
        let local = now.with_timezone(&tz);
        let digest_hour = db::i64_of(pref, "digest_hour");
        if local.hour() as i64 != digest_hour {
            continue;
        }
        let local_date = local.date_naive();
        let day_start_local = local_date.and_hms_opt(0, 0, 0).unwrap();
        let window_start = tz.from_local_datetime(&day_start_local).single().map(|d| d.with_timezone(&chrono::Utc)).unwrap_or(now);
        if pref_allows_user(db, user_id, "daily_digest").await {
            if build_digest(db, user_id, -1, "daily_digest", window_start, day_start_local + chrono::Duration::days(1), tz, &local).await? {
                sent += 1;
            }
        }
        // Weekly digest on Mondays.
        if local_date.weekday() == chrono::Weekday::Mon && pref_allows_user(db, user_id, "weekly_digest").await {
            let monday = local_date - chrono::Duration::days(local_date.weekday().num_days_from_monday() as i64);
            let week_start_local = monday.and_hms_opt(0, 0, 0).unwrap();
            let week_start = tz.from_local_datetime(&week_start_local).single().map(|d| d.with_timezone(&chrono::Utc)).unwrap_or(now);
            if build_digest(db, user_id, -2, "weekly_digest", week_start, week_start_local + chrono::Duration::days(8), tz, &local).await? {
                sent += 1;
            }
        }
    }
    Ok(sent)
}

async fn build_digest(
    db: &D1Database,
    user_id: i64,
    sentinel_id: i64,
    event_type: &str,
    window_start: chrono::DateTime<chrono::Utc>,
    upcoming_before_local: chrono::NaiveDateTime,
    tz: chrono_tz::Tz,
    local: &chrono::DateTime<chrono_tz::Tz>,
) -> ApiResult<bool> {
    let exists = first(
        db,
        "SELECT id FROM notifications WHERE user_id = ?1 AND chore_id = ?2 AND created_at >= ?3 LIMIT 1",
        &[
            json!(user_id),
            json!(sentinel_id),
            json!(window_start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        ],
    )
    .await?;
    if exists.is_some() {
        return Ok(false);
    }
    let tokens = query(
        db,
        "SELECT token FROM user_device_tokens WHERE user_id = ?1 AND is_active = 1 AND token != ''",
        &[json!(user_id)],
    )
    .await?;
    if tokens.is_empty() {
        return Ok(false);
    }
    let circles = query(
        db,
        "SELECT circle_id FROM user_circles WHERE user_id = ?1 AND is_active = 1",
        &[json!(user_id)],
    )
    .await?;
    let Some(circle_row) = circles.first() else {
        return Ok(false);
    };
    let circle_id = db::i64_of(circle_row, "circle_id");
    let before_utc = tz
        .from_local_datetime(&upcoming_before_local)
        .single()
        .map(|d| d.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| local.with_timezone(&chrono::Utc));
    let chores = query(
        db,
        "SELECT * FROM chores WHERE is_active = 1 AND circle_id = ?1 AND next_due_date IS NOT NULL AND next_due_date != '' AND (assigned_to = ?2 OR assigned_to IS NULL) AND next_due_date <= ?3 ORDER BY next_due_date",
        &[json!(circle_id), json!(user_id), json!(before_utc.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))],
    )
    .await?;
    if chores.is_empty() {
        return Ok(false);
    }
    let now_utc = local.with_timezone(&chrono::Utc);
    let mut overdue: Vec<Value> = Vec::new();
    let mut upcoming: Vec<Value> = Vec::new();
    for c in &chores {
        let due = db::opt_str(c, "next_due_date").and_then(|s| db::parse_iso(&s));
        if let Some(d) = due {
            if d < now_utc {
                overdue.push(c.clone());
            } else {
                upcoming.push(c.clone());
            }
        }
    }
    let (title, body) = if event_type == "weekly_digest" {
        let overdue_prefix = if overdue.is_empty() {
            String::new()
        } else {
            format!("{} {} overdue. ", overdue.len(), pluralize("task", overdue.len()))
        };
        if upcoming.is_empty() {
            ("📅 Your week ahead".to_string(), format!("{}Nothing new scheduled this week.", overdue_prefix).trim().to_string())
        } else {
            let first = &upcoming[0];
            let day = db::opt_str(first, "next_due_date")
                .and_then(|s| db::parse_iso(&s))
                .map(|d| d.with_timezone(&tz).format("%a").to_string())
                .unwrap_or_default();
            let name = db::str_of(first, "name");
            let body = if upcoming.len() == 1 {
                format!("{}1 task this week: {} ({}).", overdue_prefix, name, day)
            } else {
                format!("{}{} tasks this week, starting with {} ({}).", overdue_prefix, upcoming.len(), name, day)
            };
            ("📅 Your week ahead".to_string(), body)
        }
    } else {
        let total = overdue.len() + upcoming.len();
        let title = format!("🗓️ {} {} today", total, pluralize("task", total));
        let mut parts = Vec::new();
        if !upcoming.is_empty() {
            let names: Vec<String> = upcoming.iter().map(|c| db::str_of(c, "name").to_string()).collect();
            parts.push(format!("Due today: {}", summarize_names(&names)));
        }
        if !overdue.is_empty() {
            let names: Vec<String> = overdue.iter().map(|c| db::str_of(c, "name").to_string()).collect();
            parts.push(format!("Overdue: {}", summarize_names(&names)));
        }
        (title, parts.join(" · "))
    };
    let raw = json!({
        "type": event_type,
        "overdue_count": overdue.len(),
        "upcoming_count": upcoming.len(),
        "payload": {"title": title, "body": body},
    })
    .to_string();
    let now_s = local.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for t in &tokens {
        let token = db::str_of(t, "token");
        if token.is_empty() {
            continue;
        }
        let _ = execute(
            db,
            "INSERT INTO notifications (chore_id, circle_id, user_id, target_id, text, is_sent, type, scheduled_for, created_at, raw_event) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?7,?8)",
            &[
                json!(sentinel_id),
                json!(circle_id),
                json!(user_id),
                json!(token),
                json!(body),
                json!(PLATFORM_FCM),
                json!(now_s),
                json!(raw),
            ],
        )
        .await;
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Scheduled maintenance jobs
// ---------------------------------------------------------------------------

pub async fn cleanup(env: &Env, db: &D1Database) -> ApiResult<()> {
    let now = chrono::Utc::now();
    let sent_cutoff = (now - chrono::Duration::days(10)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = execute(
        db,
        "DELETE FROM notifications WHERE is_sent = 1 AND scheduled_for < ?1",
        &[json!(sent_cutoff)],
    )
    .await;

    let inactive_cutoff = (now - chrono::Duration::days(30)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = execute(
        db,
        "DELETE FROM user_device_tokens WHERE is_active = 1 AND last_active_at < ?1",
        &[json!(inactive_cutoff)],
    )
    .await;

    // Retry Bridge device sync for pending local devices.
    if let Ok(Some(client)) = bridge::active_client(env, db).await {
        let pending = query(
            db,
            "SELECT * FROM user_device_tokens WHERE is_active = 1 AND (bridge_device_id IS NULL OR bridge_device_id = '') LIMIT 50",
            &[],
        )
        .await?;
        for d in pending {
            let body = json!({
                "localDeviceId": db::str_of(&d, "device_id"),
                "token": db::str_of(&d, "token"),
                "platform": db::str_of(&d, "platform"),
                "appVersion": db::str_of(&d, "app_version"),
                "deviceModel": db::str_of(&d, "device_model"),
            });
            match client.register_device(&body).await {
                Ok(resp) => {
                    let id = resp.get("bridgeDeviceId").and_then(|v| v.as_str()).unwrap_or("");
                    let _ = execute(
                        db,
                        "UPDATE user_device_tokens SET bridge_device_id = ?1, bridge_registered_at = ?2, bridge_sync_status = 'synced' WHERE id = ?3",
                        &[json!(id), json!(now_iso()), json!(db::i64_of(&d, "id"))],
                    )
                    .await;
                }
                Err(_) => {
                    let _ = execute(
                        db,
                        "UPDATE user_device_tokens SET bridge_sync_status = 'failed' WHERE id = ?1",
                        &[json!(db::i64_of(&d, "id"))],
                    )
                    .await;
                }
            }
        }
    }
    Ok(())
}
