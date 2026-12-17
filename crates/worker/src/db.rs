use crate::error::{ApiError, ApiResult};
use serde_json::Value;
use worker::*;
use wasm_bindgen::JsValue;

pub fn database(env: &Env) -> ApiResult<D1Database> {
    env.d1("DB").map_err(|e| ApiError::internal(format!("D1 binding DB: {e}")))
}

fn bind_stmt(db: &D1Database, sql: &str, params: &[Value]) -> ApiResult<D1PreparedStatement> {
    let stmt = db.prepare(sql.to_string());
    if params.is_empty() {
        return Ok(stmt);
    }
    let mut js_params: Vec<JsValue> = Vec::with_capacity(params.len());
    for p in params {
        let v = match p {
            Value::Null => JsValue::NULL,
            Value::Bool(b) => JsValue::from_bool(*b),
            Value::Number(n) => n
                .as_i64()
                .map(|i| JsValue::from_f64(i as f64))
                .or_else(|| n.as_f64().map(JsValue::from_f64))
                .unwrap_or(JsValue::NULL),
            Value::String(s) => JsValue::from_str(s),
            other => JsValue::from_str(&other.to_string()),
        };
        js_params.push(v);
    }
    stmt.bind(&js_params).map_err(ApiError::from)
}

pub async fn query(db: &D1Database, sql: &str, params: &[Value]) -> ApiResult<Vec<Value>> {
    let stmt = bind_stmt(db, sql, params)?;
    let res = stmt.all().await.map_err(|e| ApiError::internal(format!("query failed: {e}")))?;
    if !res.success() {
        return Err(ApiError::internal(
            res.error().unwrap_or_else(|| "query failed".to_string()),
        ));
    }
    res.results::<Value>()
        .map_err(|e| ApiError::internal(format!("decode error: {e}")))
}

pub async fn first(db: &D1Database, sql: &str, params: &[Value]) -> ApiResult<Option<Value>> {
    let mut rows = query(db, sql, params).await?;
    Ok(if rows.is_empty() { None } else { Some(rows.remove(0)) })
}

pub struct WriteResult {
    pub changes: i64,
    pub last_row_id: i64,
}

pub async fn execute(db: &D1Database, sql: &str, params: &[Value]) -> ApiResult<WriteResult> {
    let stmt = bind_stmt(db, sql, params)?;
    let res = stmt.run().await.map_err(|e| ApiError::internal(format!("execute failed: {e}")))?;
    if !res.success() {
        return Err(ApiError::internal(
            res.error().unwrap_or_else(|| "execute failed".to_string()),
        ));
    }
    let meta = res.meta().ok().flatten();
    Ok(WriteResult {
        changes: meta.as_ref().and_then(|m| m.changes).unwrap_or(0) as i64,
        last_row_id: meta.as_ref().and_then(|m| m.last_row_id).unwrap_or(0),
    })
}

// ── JSON row helpers ────────────────────────────────────────────────────────

pub fn i64_of(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn opt_i64(v: &Value, key: &str) -> Option<i64> {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) if !s.is_empty() => s.parse().ok(),
        _ => None,
    }
}

pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("")
}

pub fn opt_str(v: &Value, key: &str) -> Option<String> {
    match v.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

pub fn bool_of(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

pub fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn parse_iso(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&chrono::Utc))
}

/// SQLite stores booleans as integers in D1.
pub fn int_bool(b: bool) -> Value {
    Value::from(if b { 1 } else { 0 })
}

/// JSON-encode a field for TEXT/JSON columns.
pub fn json_text(v: &Value) -> Value {
    Value::String(v.to_string())
}
