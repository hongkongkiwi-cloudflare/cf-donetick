// Third-party auth callbacks: Google, Apple, generic OAuth2.
use crate::auth::{self, hash_password, random_hex};
use crate::db::{self, execute, first, now_iso};
use crate::error::{ApiError, ApiResult};
use crate::httpc;
use crate::routes::auth_routes::{generate_tokens, token_response};
use crate::routes::{body_json, ok_json, parse_id, str_field, users};
use crate::jwt;
use serde::Deserialize;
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

fn env_flag(env: &Env, name: &str) -> bool {
    matches!(env_str(env, name).to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

#[derive(Deserialize)]
struct OAuth2Claims {
    #[serde(default)]
    sub: String,
    #[serde(default)]
    preferred_username: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    picture: String,
    #[serde(default)]
    groups: Vec<String>,
}

struct Identity {
    username: String,
    email: String,
    display_name: String,
    image: String,
    provider: i64,
    groups: Vec<String>,
}

async fn find_by_email(db: &D1Database, email: &str) -> ApiResult<Option<Value>> {
    first(db, "SELECT * FROM users WHERE email = ?1", &[json!(email)]).await
}

fn resolve_role(env: &Env, groups: &[String]) -> Option<String> {
    let split = |s: String| -> Vec<String> {
        s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
    };
    let admins = split(env_str(env, "OIDC_ADMIN_GROUPS"));
    let managers = split(env_str(env, "OIDC_MANAGER_GROUPS"));
    if admins.is_empty() && managers.is_empty() {
        return None;
    }
    if groups.iter().any(|g| admins.contains(g)) {
        Some("admin".into())
    } else if groups.iter().any(|g| managers.contains(g)) {
        Some("manager".into())
    } else {
        Some("member".into())
    }
}

async fn create_identity_user(env: &Env, db: &D1Database, id: &Identity) -> ApiResult<Value> {
    let password = hash_password(&random_hex(12))?;
    let now = now_iso();
    let inserted = execute(
        db,
        "INSERT INTO users (username, email, password, display_name, image, provider, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        &[
            json!(id.username),
            json!(id.email),
            json!(password),
            json!(id.display_name),
            json!(id.image),
            json!(id.provider),
            json!(now),
        ],
    )
    .await?;
    let user_id = inserted.last_row_id;

    let single_circle = env_flag(env, "SINGLE_CIRCLE_INSTANCE");
    let (circle_id, role) = if single_circle {
        let shared = match first(db, "SELECT id FROM circles WHERE id = 1", &[]).await? {
            Some(c) => db::i64_of(&c, "id"),
            None => {
                let c = execute(
                    db,
                    "INSERT INTO circles (name, created_by, created_at, updated_at, invite_code) VALUES ('Home', ?1, ?2, ?2, ?3)",
                    &[json!(user_id), json!(now), json!(random_hex(4))],
                )
                .await?;
                c.last_row_id
            }
        };
        let role = resolve_role(env, &id.groups).unwrap_or_else(|| "member".into());
        (shared, role)
    } else {
        let name = if id.display_name.is_empty() {
            "My".to_string()
        } else {
            id.display_name.clone()
        };
        let c = execute(
            db,
            "INSERT INTO circles (name, created_by, created_at, updated_at, invite_code) VALUES (?1, ?2, ?3, ?3, ?4)",
            &[json!(format!("{name}'s circle")), json!(user_id), json!(now), json!(random_hex(4))],
        )
        .await?;
        (c.last_row_id, "admin".to_string())
    };

    execute(
        db,
        "INSERT INTO user_circles (user_id, circle_id, role, is_active, created_at, updated_at, points, points_redeemed) VALUES (?1, ?2, ?3, 1, ?4, ?4, 0, 0)",
        &[json!(user_id), json!(circle_id), json!(role), json!(now)],
    )
    .await?;
    execute(db, "UPDATE users SET circle_id = ?1 WHERE id = ?2", &[json!(circle_id), json!(user_id)]).await?;
    execute(
        db,
        "INSERT OR IGNORE INTO storage_usages (user_id, circle_id, used_bytes) VALUES (?1, ?2, 0)",
        &[json!(user_id), json!(circle_id)],
    )
    .await?;
    first(db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .ok_or_else(|| ApiError::internal("Unable to create user"))
}

async fn sync_role(db: &D1Database, user_id: i64, circle_id: i64, groups: &[String], env: &Env) {
    if let Some(role) = resolve_role(env, groups) {
        let _ = execute(
            db,
            "UPDATE user_circles SET role = ?1, updated_at = ?2 WHERE user_id = ?3 AND circle_id = ?4",
            &[json!(role), json!(now_iso()), json!(user_id), json!(circle_id)],
        )
        .await;
    }
}

async fn finish_login(env: &Env, db: &D1Database, user: Value, auth_method: &str, groups: &[String], picture: &str) -> ApiResult<Response> {
    let user_id = db::i64_of(&user, "id");
    let username = db::str_of(&user, "username").to_string();
    let circle_id = db::i64_of(&user, "circle_id");
    if db::bool_of(&user, "mfa_enabled") {
        let token = random_hex(24);
        let now = chrono::Utc::now();
        execute(
            db,
            "INSERT INTO mfa_sessions (session_token, user_id, auth_method, verified, created_at, expires_at, user_data) VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6)",
            &[
                json!(token),
                json!(user_id),
                json!(auth_method),
                json!(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                json!((now + chrono::Duration::minutes(10)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                json!(username),
            ],
        )
        .await?;
        return ok_json(json!({ "mfaRequired": true, "sessionToken": token }));
    }
    if auth_method == "oauth2" {
        if db::str_of(&user, "image").is_empty() && !picture.is_empty() {
            let _ = execute(db, "UPDATE users SET image = ?1 WHERE id = ?2", &[json!(picture), json!(user_id)]).await;
        }
        sync_role(db, user_id, circle_id, groups, env).await;
    }
    let pair = generate_tokens(env, db, user_id, &username, None).await?;
    let fresh = first(db, "SELECT * FROM users WHERE id = ?1", &[json!(user_id)])
        .await?
        .unwrap_or(user);
    ok_json(token_response(&pair, &users::user_json(&fresh, false)))
}

async fn handle_google(env: &Env, db: &D1Database, body: &Value) -> ApiResult<Response> {
    let token = str_field(body, "token").unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::bad_request("Invalid request: token is required"));
    }
    let info = httpc::get_json(
        &format!("https://oauth2.googleapis.com/tokeninfo?access_token={}", httpc::url_encode(&token)),
        vec![],
    )
    .await
    .map_err(|_| ApiError::bad_request("Invalid token"))?;
    if info.status >= 400 {
        return Err(ApiError::bad_request("Invalid token"));
    }
    let aud = info.body.get("aud").and_then(|v| v.as_str()).unwrap_or("");
    let allowed: Vec<String> = ["GOOGLE_CLIENT_ID", "GOOGLE_IOS_CLIENT_ID", "GOOGLE_ANDROID_CLIENT_ID"]
        .iter()
        .map(|k| env_str(env, k))
        .filter(|s| !s.is_empty())
        .collect();
    if !allowed.is_empty() && !allowed.iter().any(|a| a == aud) {
        return Err(ApiError::bad_request("Invalid token"));
    }
    let userinfo = httpc::get_json(
        &format!("https://www.googleapis.com/oauth2/v1/userinfo?access_token={}", httpc::url_encode(&token)),
        vec![],
    )
    .await
    .map_err(|_| ApiError::bad_request("Invalid token"))?;
    if userinfo.status >= 400 {
        return Err(ApiError::bad_request("Invalid token"));
    }
    let u = &userinfo.body;
    let email = u.get("email").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if email.is_empty() {
        return Err(ApiError::bad_request("Invalid token"));
    }
    let user = match find_by_email(db, &email).await? {
        Some(u) => u,
        None => {
            let id = Identity {
                username: u.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                email: email.clone(),
                display_name: u.get("given_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                image: u.get("picture").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                provider: 2,
                groups: vec![],
            };
            create_identity_user(env, db, &id).await?
        }
    };
    finish_login(env, db, user, "google", &[], "").await
}

#[derive(Deserialize)]
struct AppleClaims {
    #[serde(default)]
    sub: String,
    #[serde(default)]
    email: String,
    #[serde(default)]
    email_verified: Value,
    #[serde(default)]
    is_private_email: Value,
}

async fn handle_apple(env: &Env, db: &D1Database, body: &Value) -> ApiResult<Response> {
    let result = body.get("data").and_then(|d| d.get("result"));
    let id_token = result.and_then(|r| r.get("idToken")).and_then(|v| v.as_str()).unwrap_or("");
    let access_token = result
        .and_then(|r| r.get("accessToken"))
        .and_then(|a| a.get("token"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let jwt = if id_token.len() >= 100 { id_token } else { access_token };
    if jwt.is_empty() {
        return Err(ApiError::bad_request("Invalid Apple ID token"));
    }
    let kid = jwt::kid(jwt).map_err(|_| ApiError::bad_request("Invalid Apple ID token"))?;
    let keys = httpc::get_json("https://appleid.apple.com/auth/keys", vec![])
        .await
        .map_err(|_| ApiError::bad_request("Invalid Apple ID token"))?;
    let key = keys
        .body
        .get("keys")
        .and_then(|k| k.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|k| k.get("kid").and_then(|v| v.as_str()) == Some(kid.as_str()))
                .cloned()
        })
        .ok_or_else(|| ApiError::bad_request("Invalid Apple ID token"))?;
    let n = key.get("n").and_then(|v| v.as_str()).unwrap_or("");
    let e = key.get("e").and_then(|v| v.as_str()).unwrap_or("");
    let payload: Value = jwt::decode_rs256(jwt, n, e)
        .map_err(|_| ApiError::bad_request("Invalid Apple ID token"))?;
    jwt::check_exp(&payload).map_err(|_| ApiError::bad_request("Invalid Apple ID token"))?;
    let client_id = env_str(env, "APPLE_CLIENT_ID");
    if payload.get("iss").and_then(|v| v.as_str()) != Some("https://appleid.apple.com") {
        return Err(ApiError::bad_request("Invalid Apple ID token"));
    }
    let aud_ok = match payload.get("aud") {
        Some(Value::String(s)) => *s == client_id,
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(client_id.as_str())),
        _ => false,
    };
    if !aud_ok {
        return Err(ApiError::bad_request("Invalid Apple ID token"));
    }
    let claims: AppleClaims = serde_json::from_value(payload)
        .map_err(|_| ApiError::bad_request("Invalid Apple ID token"))?;
    if claims.email.is_empty() {
        return Err(ApiError::bad_request("Invalid Apple ID token"));
    }
    let profile = result.and_then(|r| r.get("profile"));
    let given = profile.and_then(|p| p.get("givenName")).and_then(|v| v.as_str()).unwrap_or("");
    let user = match find_by_email(db, &claims.email).await? {
        Some(u) => u,
        None => {
            let display = if given.is_empty() { claims.email.clone() } else { given.to_string() };
            let id = Identity {
                username: claims.sub.clone(),
                email: claims.email.clone(),
                display_name: display,
                image: String::new(),
                provider: 3,
                groups: vec![],
            };
            create_identity_user(env, db, &id).await?
        }
    };
    finish_login(env, db, user, "apple", &[], "").await
}

async fn handle_oauth2(env: &Env, db: &D1Database, body: &Value) -> ApiResult<Response> {
    let code = str_field(body, "code").unwrap_or_default();
    if code.is_empty() {
        return Err(ApiError::bad_request("Authorization code is required"));
    }
    let redirect_uri = str_field(body, "redirect_uri").unwrap_or_default();
    let verifier = str_field(body, "verifier").unwrap_or_default();
    let client_id = env_str(env, "OAUTH2_CLIENT_ID");
    let client_secret = env_secret(env, "OAUTH2_CLIENT_SECRET");
    if client_id.is_empty() || client_secret.is_empty() {
        return Err(ApiError::internal("Failed to exchange authorization code for token"));
    }
    let token_url = env_str(env, "OAUTH2_TOKEN_URL");
    let redirect = if redirect_uri.is_empty() { env_str(env, "OAUTH2_REDIRECT_URL") } else { redirect_uri };
    let pkce = env_flag(env, "OAUTH2_PKCE");
    if pkce && verifier.is_empty() {
        return Err(ApiError::bad_request("verifier is empty"));
    }
    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("client_id", &client_id),
        ("client_secret", &client_secret),
    ];
    if pkce {
        form.push(("code_verifier", &verifier));
    }
    let resp = httpc::post_form(&token_url, vec![("Accept".into(), "application/json".into())], &form).await?;
    if resp.status >= 400 {
        let err_text = resp.text.clone();
        if err_text.contains("invalid_grant") {
            return Err(ApiError::bad_request(
                "Authorization code is invalid, expired, or already used. Please try the authentication process again.",
            ));
        }
        return Err(ApiError::internal("Failed to exchange authorization code for token"));
    }
    let access_token = resp
        .body
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if access_token.is_empty() {
        return Err(ApiError::internal("Failed to exchange authorization code for token"));
    }
    let userinfo_url = env_str(env, "OAUTH2_USERINFO_URL");
    let claims_resp = httpc::get_json(
        &userinfo_url,
        vec![
            ("Authorization".into(), format!("Bearer {access_token}")),
            ("Accept".into(), "application/json".into()),
        ],
    )
    .await?;
    let claims: OAuth2Claims = serde_json::from_value(claims_resp.body)
        .map_err(|_| ApiError::internal("failed to unmarshal claims"))?;
    if claims.email.is_empty() {
        return Err(ApiError::bad_request("Email not provided by identity provider"));
    }
    let picture_valid = if claims.picture.starts_with("http") {
        claims.picture.clone()
    } else {
        String::new()
    };
    let user = match find_by_email(db, &claims.email).await? {
        Some(u) => u,
        None => {
            let username = if claims.preferred_username.is_empty() {
                claims.email.clone()
            } else {
                claims.preferred_username.clone()
            };
            let id = Identity {
                username,
                email: claims.email.clone(),
                display_name: claims.name.clone(),
                image: picture_valid.clone(),
                provider: 1,
                groups: claims.groups.clone(),
            };
            create_identity_user(env, db, &id).await?
        }
    };
    finish_login(env, db, user, "oauth2", &claims.groups, &picture_valid).await
}

pub async fn callback(mut req: Request, env: Env, provider: &str) -> ApiResult<Response> {
    let db = db::database(&env)?;
    let body = body_json(&mut req).await?;
    match provider {
        "google" => handle_google(&env, &db, &body).await,
        "apple" => handle_apple(&env, &db, &body).await,
        "oauth2" => handle_oauth2(&env, &db, &body).await,
        _ => Err(ApiError::bad_request("Unsupported authentication provider")),
    }
}

pub async fn _id(s: &str) -> ApiResult<i64> {
    parse_id(s)
}
