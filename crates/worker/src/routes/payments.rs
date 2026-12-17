// Stripe and RevenueCat subscription endpoints and webhooks.
use crate::auth::CurrentUser;
use crate::db::{self, execute, first, now_iso, opt_i64, parse_iso};
use crate::error::{ApiError, ApiResult};
use crate::httpc;
use crate::routes::{auth_user, body_json, ok_json, str_field};
use serde_json::{json, Value};
use worker::*;

const PROVIDER_STRIPE: i64 = 0;
const PROVIDER_REVENUECAT: i64 = 1;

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

fn csv(x: &str) -> Vec<String> {
    x.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn iso_from_unix(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn iso_from_ms(ms: i64) -> String {
    iso_from_unix(ms / 1000)
}

async fn stripe_request(env: &Env, method: Method, path: &str, form: &[(&str, &str)]) -> ApiResult<Value> {
    let key = env_secret(env, "STRIPE_SECRET_KEY");
    if key.is_empty() {
        return Err(ApiError::internal("Stripe is not configured"));
    }
    let url = format!("https://api.stripe.com/v1{path}");
    let headers = vec![("Authorization".to_string(), format!("Bearer {key}"))];
    let resp = match method {
        Method::Get => httpc::get_json(&url, headers).await?,
        _ => httpc::post_form(&url, headers, form).await?,
    };
    if resp.status >= 400 {
        let msg = resp
            .body
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or("Stripe request failed");
        return Err(ApiError::internal(format!("Stripe error: {msg}")));
    }
    Ok(resp.body)
}

fn subscription_id_field(v: &Value) -> String {
    match v.get("subscription") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) => o.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        _ => String::new(),
    }
}

fn id_field(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(o) => o.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        _ => String::new(),
    }
}

pub async fn create_subscription(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let customer = match first(&db, "SELECT * FROM stripe_customers WHERE user_id = ?1", &[json!(user.id)]).await? {
        Some(c) => c,
        None => {
            let created = stripe_request(
                &env,
                Method::Post,
                "/customers",
                &[("name", &user.display_name), ("email", &user.email)],
            )
            .await?;
            let cid = created.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if cid.is_empty() {
                return Err(ApiError::internal("Failed to create customer"));
            }
            execute(
                &db,
                "INSERT INTO stripe_customers (customer_id, user_id, circle_id, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?4)",
                &[json!(cid), json!(user.id), json!(user.circle_id), json!(now_iso())],
            )
            .await?;
            first(&db, "SELECT * FROM stripe_customers WHERE customer_id = ?1", &[json!(cid)])
                .await?
                .ok_or_else(|| ApiError::internal("Failed to save customer"))?
        }
    };
    let customer_id = db::str_of(&customer, "customer_id").to_string();
    let price_id = env_str(&env, "STRIPE_PRICE_ID");
    if price_id.is_empty() {
        return Err(ApiError::internal("Stripe price is not configured"));
    }
    let success_url = env_str(&env, "STRIPE_SUCCESS_URL");
    let cancel_url = env_str(&env, "STRIPE_CANCEL_URL");
    let session = stripe_request(
        &env,
        Method::Post,
        "/checkout/sessions",
        &[
            ("customer", &customer_id),
            ("mode", "subscription"),
            ("success_url", &success_url),
            ("cancel_url", &cancel_url),
            ("line_items[0][price]", &price_id),
            ("line_items[0][quantity]", "1"),
            ("payment_method_types[0]", "card"),
        ],
    )
    .await?;
    let session_id = session.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let session_url = session.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let payment_status = session.get("payment_status").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let _ = execute(
        &db,
        "INSERT INTO stripe_sessions (session_id, customer_id, user_id, status, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?5) ON CONFLICT(session_id) DO UPDATE SET status = excluded.status, updated_at = excluded.updated_at",
        &[json!(session_id), json!(customer_id), json!(user.id), json!(payment_status), json!(now_iso())],
    )
    .await;
    ok_json(json!({ "sessionURL": session_url }))
}

pub async fn cancel_subscription(req: Request, env: Env) -> ApiResult<Response> {
    let (user, db) = auth_user(&req, &env, "profile:read").await?;
    let sub = first(
        &db,
        "SELECT * FROM subscriptions WHERE user_id = ?1 ORDER BY updated_at DESC LIMIT 1",
        &[json!(user.id)],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("No active subscription found"))?;
    let provider = db::i64_of(&sub, "provider");
    let id = db::str_of(&sub, "id").to_string();
    let external_id = db::str_of(&sub, "external_subscription_id").to_string();
    if provider == PROVIDER_STRIPE {
        let resp = stripe_request(
            &env,
            Method::Post,
            &format!("/subscriptions/{external_id}"),
            &[("cancel_at_period_end", "true")],
        )
        .await
        .map_err(|_| ApiError::internal("Failed to cancel subscription"))?;
        let cancel_at_end = resp.get("cancel_at_period_end").and_then(|v| v.as_bool()).unwrap_or(false);
        if cancel_at_end {
            let now = now_iso();
            execute(
                &db,
                "UPDATE subscriptions SET status = 'cancelled', updated_at = ?1 WHERE id = ?2",
                &[json!(now), json!(id)],
            )
            .await?;
            execute(
                &db,
                "UPDATE stripe_subscriptions SET status = 'canceled', updated_at = ?1 WHERE subscription_id = ?2",
                &[json!(now), json!(external_id)],
            )
            .await?;
        }
    } else {
        execute(
            &db,
            "UPDATE subscriptions SET status = 'cancelled', updated_at = ?1 WHERE id = ?2",
            &[json!(now_iso()), json!(id)],
        )
        .await?;
    }
    let provider_name = if provider == PROVIDER_STRIPE { "stripe" } else { "revenuecat" };
    ok_json(json!({ "message": "Subscription cancelled", "provider": provider_name }))
}

fn request_client_ip(req: &Request) -> String {
    req.headers()
        .get("CF-Connecting-IP")
        .ok()
        .flatten()
        .or_else(|| req.headers().get("X-Forwarded-For").ok().flatten())
        .unwrap_or_default()
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

pub async fn stripe_webhook(mut req: Request, env: Env) -> ApiResult<Response> {
    let whitelist = csv(&env_str(&env, "STRIPE_WHITELISTED_IPS"));
    if !whitelist.is_empty() {
        let ip = request_client_ip(&req);
        if !whitelist.iter().any(|w| w == &ip) {
            return Err(ApiError::forbidden("Forbidden"));
        }
    }
    let db = db::database(&env)?;
    let event = body_json(&mut req).await?;
    let event_id = event.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let object = event.get("data").and_then(|d| d.get("object")).cloned().unwrap_or(Value::Null);

    match event_type.as_str() {
        "checkout.session.completed" => {
            let payment_status = object.get("payment_status").and_then(|v| v.as_str()).unwrap_or("");
            let status = object.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if payment_status != "paid" || status != "complete" {
                return ok_json(Value::Null);
            }
            let subscription_id = subscription_id_field(&object);
            let customer_id = id_field(object.get("customer").unwrap_or(&Value::Null));
            if subscription_id.is_empty() || customer_id.is_empty() {
                return ok_json(Value::Null);
            }
            let stripe_sub = stripe_request(&env, Method::Get, &format!("/subscriptions/{subscription_id}"), &[]).await?;
            let allowed_products = csv(&env_str(&env, "STRIPE_PRODUCT_IDS"));
            if !allowed_products.is_empty() {
                let owned = stripe_sub
                    .get("items")
                    .and_then(|i| i.get("data"))
                    .and_then(|d| d.as_array())
                    .map(|items| {
                        items.iter().any(|item| {
                            let prod = item
                                .get("price")
                                .and_then(|p| p.get("product"))
                                .map(id_field)
                                .unwrap_or_default();
                            allowed_products.contains(&prod)
                        })
                    })
                    .unwrap_or(false);
                if !owned {
                    return ok_json(Value::Null);
                }
            }
            let period_end = stripe_sub.get("current_period_end").and_then(|v| v.as_i64()).unwrap_or(0);
            if period_end == 0 {
                return Err(ApiError::new(500, "Internal Server Error"));
            }
            let expires_at = iso_from_unix(period_end);
            let now = now_iso();
            let _ = execute(
                &db,
                "INSERT INTO stripe_subscriptions (subscription_id, customer_id, status, created_at, updated_at, expired_at) VALUES (?1, ?2, 'active', ?3, ?3, ?4) ON CONFLICT(subscription_id) DO UPDATE SET status = 'active', expired_at = excluded.expired_at, updated_at = excluded.updated_at",
                &[json!(subscription_id), json!(customer_id), json!(now), json!(expires_at)],
            )
            .await;
            if let Some(customer) = first(&db, "SELECT * FROM stripe_customers WHERE customer_id = ?1", &[json!(customer_id)]).await? {
                let user_id = db::i64_of(&customer, "user_id");
                let circle_id = db::i64_of(&customer, "circle_id");
                let _ = execute(
                    &db,
                    "INSERT INTO subscriptions (id, user_id, circle_id, provider, external_subscription_id, external_customer_id, product_id, status, expires_at, created_at, updated_at, provider_data) VALUES (?1, ?2, ?3, 0, ?1, ?4, '', 'active', ?5, ?6, ?6, '') ON CONFLICT(id) DO UPDATE SET status = 'active', expires_at = excluded.expires_at, updated_at = excluded.updated_at",
                    &[json!(subscription_id), json!(user_id), json!(circle_id), json!(customer_id), json!(expires_at), json!(now)],
                )
                .await;
            }
            let session_id = object.get("id").and_then(|v| v.as_str()).unwrap_or(&event_id);
            let _ = execute(
                &db,
                "UPDATE stripe_sessions SET status = ?1, updated_at = ?2 WHERE session_id = ?3 OR session_id = ?4",
                &[json!(status), json!(now), json!(session_id), json!(event_id)],
            )
            .await;
        }
        "invoice.payment_succeeded" => {
            let subscription_id = subscription_id_field(&object);
            let customer_id = id_field(object.get("customer").unwrap_or(&Value::Null));
            if subscription_id.is_empty() || customer_id.is_empty() {
                return ok_json(Value::Null);
            }
            let stripe_sub = stripe_request(&env, Method::Get, &format!("/subscriptions/{subscription_id}"), &[]).await?;
            let period_end = stripe_sub.get("current_period_end").and_then(|v| v.as_i64()).unwrap_or(0);
            if period_end == 0 {
                return Err(ApiError::new(500, "Internal Server Error"));
            }
            let expires_at = iso_from_unix(period_end);
            let invoice_id = object.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let period_start = object.get("period_start").and_then(|v| v.as_i64()).unwrap_or(0);
            let invoice_period_end = object.get("period_end").and_then(|v| v.as_i64()).unwrap_or(0);
            let now = now_iso();
            let _ = execute(
                &db,
                "INSERT OR REPLACE INTO stripe_invoices (invoice_id, amount, received_at, status, subscription_id, customer_id, period_start, period_end) VALUES (?1, ?2, ?3, 'paid', ?4, ?5, ?6, ?7)",
                &[
                    json!(invoice_id),
                    json!(object.get("amount_paid").and_then(|v| v.as_i64()).unwrap_or(0)),
                    json!(now),
                    json!(subscription_id),
                    json!(customer_id),
                    json!(iso_from_unix(period_start)),
                    json!(iso_from_unix(invoice_period_end)),
                ],
            )
            .await;
            let _ = execute(
                &db,
                "UPDATE stripe_subscriptions SET status = 'active', expired_at = ?1, updated_at = ?2 WHERE subscription_id = ?3",
                &[json!(expires_at), json!(now), json!(subscription_id)],
            )
            .await;
            let _ = execute(
                &db,
                "UPDATE subscriptions SET status = 'active', expires_at = ?1, updated_at = ?2 WHERE id = ?3",
                &[json!(expires_at), json!(now), json!(subscription_id)],
            )
            .await;
        }
        _ => {}
    }
    ok_json(Value::Null)
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

async fn find_sub_by_id(db: &D1Database, id: &str) -> ApiResult<Option<Value>> {
    first(db, "SELECT * FROM subscriptions WHERE id = ?1 AND provider = 1", &[json!(id)]).await
}

fn rc_user_id(event: &Value) -> i64 {
    let app_user = event.get("app_user_id").and_then(|v| v.as_str()).unwrap_or("");
    if let Ok(id) = app_user.parse::<i64>() {
        if id > 0 {
            return id;
        }
    }
    let attr = event
        .get("subscriber_attributes")
        .and_then(|a| a.get("$userId"))
        .and_then(|u| u.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    attr.parse::<i64>().unwrap_or(0)
}

fn rc_subscription_id(event: &Value) -> String {
    let orig = event.get("original_transaction_id").and_then(|v| v.as_str()).unwrap_or("");
    if !orig.is_empty() {
        return orig.to_string();
    }
    event.get("app_user_id").and_then(|v| v.as_str()).unwrap_or("").to_string()
}

fn rc_expires_at(event: &Value) -> Option<String> {
    event.get("expiration_at_ms").and_then(|v| v.as_i64()).map(iso_from_ms)
}

async fn rc_initial_purchase(db: &D1Database, event: &Value) -> ApiResult<()> {
    let user_id = rc_user_id(event);
    if user_id <= 0 {
        return Ok(());
    }
    let Some(user) = first(db, "SELECT id, circle_id FROM users WHERE id = ?1", &[json!(user_id)]).await? else {
        return Ok(());
    };
    let sub_id = rc_subscription_id(event);
    if sub_id.is_empty() {
        return Ok(());
    }
    let app_user_id = event.get("app_user_id").and_then(|v| v.as_str()).unwrap_or("");
    let product_id = event.get("product_id").and_then(|v| v.as_str()).unwrap_or("");
    let expires = rc_expires_at(event);
    let now = now_iso();
    execute(
        db,
        "INSERT INTO subscriptions (id, user_id, circle_id, provider, external_subscription_id, external_customer_id, product_id, status, expires_at, created_at, updated_at, provider_data) VALUES (?1, ?2, ?3, 1, ?1, ?4, ?5, 'active', ?6, ?7, ?7, ?8) ON CONFLICT(id) DO UPDATE SET user_id = excluded.user_id, circle_id = excluded.circle_id, external_customer_id = excluded.external_customer_id, product_id = excluded.product_id, status = 'active', expires_at = excluded.expires_at, updated_at = excluded.updated_at, provider_data = excluded.provider_data",
        &[
            json!(sub_id),
            json!(user_id),
            json!(db::i64_of(&user, "circle_id")),
            json!(app_user_id),
            json!(product_id),
            json!(expires),
            json!(now),
            json!(event.to_string()),
        ],
    )
    .await?;
    Ok(())
}

async fn rc_find(db: &D1Database, event: &Value) -> ApiResult<Option<Value>> {
    let orig = event.get("original_transaction_id").and_then(|v| v.as_str()).unwrap_or("");
    let app_user = event.get("app_user_id").and_then(|v| v.as_str()).unwrap_or("");
    if !orig.is_empty() {
        if let Some(s) = find_sub_by_id(db, orig).await? {
            return Ok(Some(s));
        }
    }
    if !app_user.is_empty() {
        if let Some(s) = find_sub_by_id(db, app_user).await? {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

pub async fn revenuecat_webhook(mut req: Request, env: Env) -> ApiResult<Response> {
    let secret = env_secret(&env, "REVENUECAT_AUTH_SECRET");
    if secret.is_empty() {
        return Err(ApiError::new(503, "Webhook not configured"));
    }
    let auth = req.headers().get("Authorization").ok().flatten().unwrap_or_default();
    if !constant_time_eq(&auth, &secret) {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let db = db::database(&env)?;
    let payload = body_json(&mut req).await?;
    let event = payload.get("event").cloned().unwrap_or(Value::Null);
    let event_id = event.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if !event_id.is_empty() {
        let exists = first(&db, "SELECT id FROM revenuecat_events WHERE id = ?1", &[json!(event_id)]).await?;
        if exists.is_some() {
            return ok_json(json!("Event already processed"));
        }
    }
    let app_user_id = event.get("app_user_id").and_then(|v| v.as_str()).unwrap_or("");
    let store = event.get("store").and_then(|v| v.as_str()).unwrap_or("");
    let product_id = event.get("product_id").and_then(|v| v.as_str()).unwrap_or("");

    match event_type.as_str() {
        "INITIAL_PURCHASE" => rc_initial_purchase(&db, &event).await?,
        "RENEWAL" => {
            if let Some(sub) = rc_find(&db, &event).await? {
                let expires = rc_expires_at(&event);
                execute(
                    &db,
                    "UPDATE subscriptions SET status = 'active', product_id = ?1, expires_at = COALESCE(?2, expires_at), updated_at = ?3 WHERE id = ?4",
                    &[json!(product_id), json!(expires), json!(now_iso()), json!(db::str_of(&sub, "id"))],
                )
                .await?;
            } else {
                rc_initial_purchase(&db, &event).await?;
            }
        }
        "CANCELLATION" => {}
        "EXPIRATION" => {
            if let Some(sub) = rc_find(&db, &event).await? {
                execute(
                    &db,
                    "UPDATE subscriptions SET status = 'expired', updated_at = ?1 WHERE id = ?2",
                    &[json!(now_iso()), json!(db::str_of(&sub, "id"))],
                )
                .await?;
            }
        }
        "BILLING_ISSUE" => {
            if let (Some(grace), Some(sub)) = (event.get("grace_period_expiration_at_ms").and_then(|v| v.as_i64()), rc_find(&db, &event).await?) {
                let grace_s = iso_from_ms(grace);
                let current = db::opt_str(&sub, "expires_at").and_then(|s| parse_iso(&s));
                let grace_dt = parse_iso(&grace_s);
                if db::str_of(&sub, "status") == "active"
                    && current.is_some()
                    && grace_dt.is_some()
                    && grace_dt > current
                {
                    execute(
                        &db,
                        "UPDATE subscriptions SET expires_at = ?1, updated_at = ?2 WHERE id = ?3",
                        &[json!(grace_s), json!(now_iso()), json!(db::str_of(&sub, "id"))],
                    )
                    .await?;
                }
            }
        }
        "PRODUCT_CHANGE" => {
            if let Some(sub) = rc_find(&db, &event).await? {
                let expires = rc_expires_at(&event);
                execute(
                    &db,
                    "UPDATE subscriptions SET product_id = ?1, expires_at = COALESCE(?2, expires_at), updated_at = ?3 WHERE id = ?4",
                    &[json!(product_id), json!(expires), json!(now_iso()), json!(db::str_of(&sub, "id"))],
                )
                .await?;
            }
        }
        "TRANSFER" => {
            let from: Vec<String> = event
                .get("transferred_from")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            let to: Vec<String> = event
                .get("transferred_to")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            for alias in &to {
                let Ok(uid) = alias.parse::<i64>() else { continue };
                if uid <= 0 {
                    continue;
                }
                let Some(user) = first(&db, "SELECT id, circle_id FROM users WHERE id = ?1", &[json!(uid)]).await? else {
                    continue;
                };
                let circle_id = db::i64_of(&user, "circle_id");
                for f in &from {
                    let _ = execute(
                        &db,
                        "UPDATE subscriptions SET user_id = ?1, circle_id = ?2, external_customer_id = ?3, updated_at = ?4 WHERE provider = 1 AND (external_subscription_id = ?5 OR external_customer_id = ?5)",
                        &[json!(uid), json!(circle_id), json!(alias), json!(now_iso()), json!(f)],
                    )
                    .await;
                }
                break;
            }
        }
        _ => {}
    }

    if !event_id.is_empty() {
        let _ = execute(
            &db,
            "INSERT OR IGNORE INTO revenuecat_events (id, type, app_user_id, raw, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            &[json!(event_id), json!(event_type), json!(app_user_id), json!(event.to_string()), json!(now_iso())],
        )
        .await;
    }
    let _ = (store, PROVIDER_REVENUECAT);
    ok_json(json!("OK"))
}

pub async fn _unused(_user: &CurrentUser, _cid: Option<i64>) -> Option<i64> {
    opt_i64(&json!({}), "x")
}
