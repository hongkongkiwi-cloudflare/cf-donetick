// Health and runtime configuration endpoint used by clients.
use crate::error::ApiResult;
use crate::routes::ok_json;
use serde_json::json;
use worker::*;

fn env_str(env: &Env, name: &str) -> String {
    env.var(name).ok().map(|v| v.to_string()).unwrap_or_default()
}

fn env_flag(env: &Env, name: &str) -> bool {
    matches!(env_str(env, name).to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

pub async fn health(_req: Request, env: Env) -> ApiResult<Response> {
    ok_json(json!({
        "status": "healthy",
        "version": env_str(&env, "API_VERSION"),
        "commit": env_str(&env, "API_COMMIT"),
    }))
}

pub async fn get_resource(_req: Request, env: Env) -> ApiResult<Response> {
    let scopes: Vec<String> = env_str(&env, "OAUTH2_SCOPES")
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let bridge_enabled = env_flag(&env, "BRIDGE_ENABLED") || !env_str(&env, "BRIDGE_BASE_URL").is_empty();
    ok_json(json!({
        "identity_provider": {
            "auth_url": env_str(&env, "OAUTH2_AUTH_URL"),
            "client_id": env_str(&env, "OAUTH2_CLIENT_ID"),
            "name": env_str(&env, "OAUTH2_NAME"),
            "scopes": scopes,
            "pkce": env_flag(&env, "OAUTH2_PKCE"),
        },
        "min_version": env_str(&env, "MIN_CLIENT_VERSION"),
        "api_version": env_str(&env, "API_VERSION"),
        "api_commit": env_str(&env, "API_COMMIT"),
        "is_user_creation_disabled": env_flag(&env, "IS_USER_CREATION_DISABLED"),
        "single_circle_instance": env_flag(&env, "SINGLE_CIRCLE_INSTANCE"),
        "disable_password_auth": env_flag(&env, "DISABLE_PASSWORD_AUTH"),
        "bridge_enabled": bridge_enabled,
    }))
}
