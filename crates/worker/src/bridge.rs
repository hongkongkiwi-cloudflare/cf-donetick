// Donetick Bridge client: hosted push-relay integration.
use crate::db::{self, execute, first, now_iso};
use crate::error::{ApiError, ApiResult};
use crate::httpc;
use serde_json::{json, Value};
use worker::*;

#[derive(Clone, Debug)]
pub struct BridgeClient {
    pub base_url: String,
    pub instance_id: String,
    pub instance_token: String,
    pub timeout_seconds: i64,
}

impl BridgeClient {
    pub fn enabled(&self) -> bool {
        !self.base_url.is_empty() && !self.instance_token.is_empty()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        idempotency_key: Option<&str>,
    ) -> ApiResult<(u16, Value)> {
        let mut headers = vec![
            ("Authorization".to_string(), format!("Bearer {}", self.instance_token)),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        if let Some(k) = idempotency_key {
            headers.push(("Idempotency-Key".to_string(), k.to_string()));
        }
        let url = self.url(path);
        let method = match method {
            Method::Get => Method::Get,
            Method::Put => Method::Put,
            Method::Delete => Method::Delete,
            _ => Method::Post,
        };
        let resp = match (body, method) {
            (Some(b), _) => httpc::post_json(&url, headers, &b).await,
            (None, Method::Delete) => httpc::delete(&url, headers).await,
            (None, _) => httpc::get_json(&url, headers).await,
        };
        match resp {
            Ok(r) => Ok((r.status, r.body)),
            Err(_) => Err(ApiError::new(503, "Bridge is unavailable").coded("SERVICE_UNAVAILABLE")),
        }
    }

    fn map_err(status: u16, body: &Value) -> ApiError {
        let code = body
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        match code {
            "UNAUTHORIZED" => ApiError::new(409, "Bridge instance token was rejected").coded("REVOKED_TOKEN"),
            "VALIDATION_ERROR" | "BAD_REQUEST" => ApiError::bad_request("Bridge rejected the request").coded("VALIDATION_ERROR"),
            "DEVICE_LIMIT_REACHED" => ApiError::forbidden("Bridge device limit reached").coded("DEVICE_LIMIT_REACHED"),
            "QUOTA_EXCEEDED" => ApiError::forbidden("Bridge notification quota exceeded").coded("QUOTA_EXCEEDED"),
            "RATE_LIMITED" => ApiError::new(429, "Bridge rate limit reached").coded("RATE_LIMITED"),
            "REQUEST_IN_PROGRESS" | "CONFLICT" => ApiError::new(409, "Bridge request already in progress").coded("CONFLICT"),
            "NOT_FOUND" => ApiError::not_found("Bridge resource not found").coded("NOT_FOUND"),
            _ if status >= 500 => ApiError::new(503, "Bridge is unavailable").coded("SERVICE_UNAVAILABLE"),
            _ => ApiError::bad_request("Bridge rejected the request").coded("VALIDATION_ERROR"),
        }
    }

    pub async fn instance_status(&self) -> ApiResult<Value> {
        let (status, body) = self.send(Method::Get, "/v1/instance/status", None, None).await?;
        if !(200..300).contains(&status) {
            return Err(Self::map_err(status, &body));
        }
        Ok(body)
    }

    pub async fn register_device(&self, body: &Value) -> ApiResult<Value> {
        let (status, resp) = self.send(Method::Post, "/v1/devices", Some(body.clone()), None).await?;
        if !(200..300).contains(&status) {
            return Err(Self::map_err(status, &resp));
        }
        Ok(resp)
    }

    pub async fn update_device(&self, bridge_device_id: &str, body: &Value) -> ApiResult<()> {
        let path = format!("/v1/devices/{bridge_device_id}");
        let (status, resp) = self.send(Method::Put, &path, Some(body.clone()), None).await?;
        if !(200..300).contains(&status) {
            return Err(Self::map_err(status, &resp));
        }
        Ok(())
    }

    pub async fn deactivate_device(&self, bridge_device_id: &str) -> ApiResult<()> {
        let path = format!("/v1/devices/{bridge_device_id}");
        let (status, resp) = self.send(Method::Delete, &path, None, None).await?;
        if !(200..300).contains(&status) {
            return Err(Self::map_err(status, &resp));
        }
        Ok(())
    }

    pub async fn send_notification(
        &self,
        idempotency_key: &str,
        targets: Vec<(String, String)>,
        title: &str,
        body: &str,
        data: Value,
    ) -> ApiResult<Value> {
        let payload = json!({
            "targets": targets.iter().map(|(id, token)| json!({"bridgeDeviceId": id, "token": token})).collect::<Vec<_>>(),
            "notification": {"title": title, "body": body, "data": data},
            "options": {"androidChannelId": "donetick_notifications", "sound": "default", "badge": 1},
        });
        let (status, resp) = self
            .send(Method::Post, "/v1/notifications", Some(payload), Some(idempotency_key))
            .await?;
        if !(200..300).contains(&status) {
            return Err(Self::map_err(status, &resp));
        }
        Ok(resp)
    }
}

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

pub fn env_flag(env: &Env, name: &str, default: bool) -> bool {
    match env.var(name) {
        Ok(v) => match v.to_string().trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

/// Load the active Bridge connection: stored settings row wins over env config.
pub async fn active_client(env: &Env, db: &D1Database) -> ApiResult<Option<BridgeClient>> {
    if let Some(row) = first(db, "SELECT * FROM bridge_settings WHERE id = 1", &[]).await? {
        if db::bool_of(&row, "enabled") {
            let client = BridgeClient {
                base_url: db::str_of(&row, "base_url").to_string(),
                instance_id: db::str_of(&row, "instance_id").to_string(),
                instance_token: db::str_of(&row, "instance_token").to_string(),
                timeout_seconds: db::i64_of(&row, "timeout_seconds"),
            };
            if client.enabled() {
                return Ok(Some(client));
            }
        }
        return Ok(None);
    }
    if env_flag(env, "BRIDGE_ENABLED", false) {
        let client = BridgeClient {
            base_url: env_str(env, "BRIDGE_BASE_URL"),
            instance_id: env_str(env, "BRIDGE_INSTANCE_ID"),
            instance_token: env_secret(env, "BRIDGE_INSTANCE_TOKEN"),
            timeout_seconds: 15,
        };
        if client.enabled() {
            return Ok(Some(client));
        }
    }
    Ok(None)
}

pub async fn save_settings(env: &Env, db: &D1Database, base_url: &str, instance_id: &str, instance_token: &str) -> ApiResult<()> {
    let timeout = env_str(env, "BRIDGE_TIMEOUT_SECONDS").parse::<i64>().unwrap_or(15);
    execute(
        db,
        "INSERT INTO bridge_settings (id, enabled, base_url, instance_id, instance_token, timeout_seconds, connected_at, updated_at) VALUES (1, 1, ?1, ?2, ?3, ?4, ?5, ?5) ON CONFLICT(id) DO UPDATE SET enabled = 1, base_url = excluded.base_url, instance_id = excluded.instance_id, instance_token = excluded.instance_token, timeout_seconds = excluded.timeout_seconds, connected_at = excluded.connected_at, updated_at = excluded.updated_at",
        &[json!(base_url), json!(instance_id), json!(instance_token), json!(timeout), json!(now_iso())],
    )
    .await?;
    Ok(())
}

pub async fn clear_settings(db: &D1Database) -> ApiResult<()> {
    execute(db, "DELETE FROM bridge_settings WHERE id = 1", &[]).await?;
    Ok(())
}

/// Deterministic FNV-1a idempotency key in base36, matching the Go helper.
pub fn idempotency_key(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hash ^= 0;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        for b in part.bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("core_{}", to_base36(hash))
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

pub fn status_response(st: &Value) -> Value {
    let owner = st.get("owner").cloned().unwrap_or_else(|| json!({}));
    let plan = st.get("plan").cloned().unwrap_or_else(|| json!({}));
    let usage = st.get("usage").cloned().unwrap_or_else(|| json!({}));
    json!({
        "connected": true,
        "instanceId": st.get("instanceId").cloned().unwrap_or(Value::Null),
        "instanceName": st.get("instanceName").cloned().unwrap_or(Value::Null),
        "enabled": st.get("enabled").cloned().unwrap_or(Value::Bool(true)),
        "ownerEmailMasked": owner.get("emailMasked").cloned().unwrap_or(Value::Null),
        "ownerEmailVerified": owner.get("emailVerified").cloned().unwrap_or(Value::Bool(false)),
        "plan": plan.get("name").cloned().unwrap_or(Value::Null),
        "subscriptionStatus": plan.get("subscriptionStatus").cloned().unwrap_or(Value::Null),
        "usage": {
            "notificationsUsed": usage.get("notificationsUsed").cloned().unwrap_or(json!(0)),
            "notificationsLimit": usage.get("notificationsLimit").cloned().unwrap_or(json!(0)),
            "periodStart": usage.get("periodStart").cloned().unwrap_or(Value::Null),
            "periodEnd": usage.get("periodEnd").cloned().unwrap_or(Value::Null),
            "activeDevices": usage.get("activeDevices").cloned().unwrap_or(json!(0)),
            "deviceLimit": usage.get("deviceLimit").cloned().unwrap_or(json!(0)),
        },
    })
}
