// Server-sent events backed by the D1 realtime_events table.
use crate::auth;
use crate::db::{self, first, query};
use crate::error::{ApiError, ApiResult};
use crate::routes::{auth_user, ok_json, query_param};
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::Duration;
use worker::*;

pub async fn sse_ticket(req: Request, env: Env) -> ApiResult<Response> {
    let (user, _db) = auth_user(&req, &env, "chores:read").await?;
    let ticket = auth::random_hex(32);
    let kv = env.kv("CACHE").map_err(|e| ApiError::internal(format!("KV CACHE: {e}")))?;
    kv.put(&format!("sse:{ticket}"), user.id.to_string())
        .map_err(|e| ApiError::internal(format!("KV put failed: {e}")))?
        .expiration_ttl(60)
        .execute()
        .await
        .map_err(|e| ApiError::internal(format!("KV put failed: {e}")))?;
    ok_json(json!({ "ticket": ticket, "expiresIn": 60 }))
}

pub async fn resolve_stream_user(req: &Request, env: &Env) -> ApiResult<(i64, i64)> {
    if let Some(ticket) = query_param(req, "ticket") {
        if !ticket.is_empty() {
            if let Ok(kv) = env.kv("CACHE") {
                if let Ok(Some(val)) = kv.get(&format!("sse:{ticket}")).text().await {
                    let _ = kv.delete(&format!("sse:{ticket}")).await;
                    if let Ok(user_id) = val.parse::<i64>() {
                        let db = db::database(env)?;
                        let user = first(&db, "SELECT id, circle_id FROM users WHERE id = ?1", &[json!(user_id)])
                            .await?
                            .ok_or_else(|| ApiError::unauthorized("Invalid ticket"))?;
                        return Ok((user_id, db::i64_of(&user, "circle_id")));
                    }
                }
            }
            return Err(ApiError::unauthorized("Invalid or expired ticket"));
        }
    }
    let user = auth::authenticate(req, env, "chores:read").await?;
    Ok((user.id, user.circle_id))
}

struct StreamState {
    env: Env,
    db: D1Database,
    circle_id: i64,
    last_id: i64,
    queue: VecDeque<String>,
    ticks: u32,
    started: bool,
}

/// GET /api/v1/realtime/ws — WebSocket upgrade forwarded to the circle's
/// Durable Object realtime hub.
pub async fn ws(req: Request, env: Env) -> ApiResult<Response> {
    let (_user_id, circle_id) = resolve_stream_user(&req, &env).await?;
    let namespace = env
        .durable_object("REALTIME")
        .map_err(|e| ApiError::internal(format!("Durable Object REALTIME: {e}")))?;
    let stub = namespace
        .get_by_name(&circle_id.to_string())
        .map_err(|e| ApiError::internal(format!("Realtime hub unavailable: {e}")))?;
    stub.fetch_with_request(req)
        .await
        .map_err(|e| ApiError::internal(format!("Realtime hub request failed: {e}")))
}

pub async fn sse(req: Request, env: Env) -> ApiResult<Response> {
    let (_user_id, circle_id) = resolve_stream_user(&req, &env).await?;
    let db = db::database(&env)?;
    let initial = StreamState {
        env: env.clone(),
        db,
        circle_id,
        last_id: 0,
        queue: VecDeque::new(),
        ticks: 0,
        started: false,
    };
    let stream = stream::unfold(initial, |mut st| async move {
        if !st.started {
            st.started = true;
            let payload = json!({
                "type": "connection.established",
                "data": { "circleId": st.circle_id, "timestamp": db::now_iso() }
            });
            return Some((Ok::<Vec<u8>, worker::Error>(format!("data: {payload}\n\n").into_bytes()), st));
        }
        loop {
            if let Some(line) = st.queue.pop_front() {
                return Some((Ok(line.into_bytes()), st));
            }
            let rows = query(
                &st.db,
                "SELECT id, event_type, payload, created_at FROM realtime_events WHERE id > ?1 AND (circle_id IS NULL OR circle_id = ?2) ORDER BY id LIMIT 25",
                &[json!(st.last_id), json!(st.circle_id)],
            )
            .await
            .unwrap_or_default();
            if !rows.is_empty() {
                for row in &rows {
                    let id = db::i64_of(row, "id");
                    if id > st.last_id {
                        st.last_id = id;
                    }
                    let payload_raw = db::str_of(row, "payload");
                    let payload: Value = serde_json::from_str(payload_raw).unwrap_or(Value::Null);
                    let event = json!({
                        "type": db::str_of(row, "event_type"),
                        "data": payload,
                        "timestamp": db::str_of(row, "created_at"),
                    });
                    st.queue.push_back(format!("data: {event}\n\n"));
                }
                st.ticks = 0;
                continue;
            }
            Delay::from(Duration::from_millis(1000)).await;
            st.ticks += 1;
            if st.ticks >= 15 {
                st.ticks = 0;
                return Some((Ok(b": heartbeat\n\n".to_vec()), st));
            }
            // Keep the Worker env alive for the lifetime of the stream.
            let _ = &st.env;
        }
    });
    let headers = Headers::new();
    headers.set("Content-Type", "text/event-stream")?;
    headers.set("Cache-Control", "no-cache")?;
    headers.set("Connection", "keep-alive")?;
    headers.set("X-Accel-Buffering", "no")?;
    Ok(Response::from_stream(stream)?.with_headers(headers))
}
