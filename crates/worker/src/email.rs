// Outbound transactional email through HTTP providers (Workers has no SMTP).
// Providers: smtp2go (same API as the Go sender), resend, or none.
use crate::error::{ApiError, ApiResult};
use crate::httpc;
use base64::Engine;
use serde_json::json;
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

pub fn encode_email_code(email: &str, code: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{email}:{code}"))
}

pub fn decode_email_code(encoded: &str) -> Option<(String, String)> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let s = String::from_utf8(raw).ok()?;
    let (email, code) = s.split_once(':')?;
    Some((email.to_string(), code.to_string()))
}

fn app_host(env: &Env) -> String {
    let h = env_str(env, "APP_HOST");
    h.trim_end_matches('/').to_string()
}

async fn send(env: &Env, to: &str, subject: &str, verify_url: &str, template_id_var: &str) -> ApiResult<()> {
    let provider = env_str(env, "EMAIL_PROVIDER").to_ascii_lowercase();
    let from = env_str(env, "EMAIL_FROM");
    let key = env_secret(env, "EMAIL_API_KEY");
    if provider.is_empty() || provider == "none" || key.is_empty() {
        console_log!("email not configured; skipping send to {to} ({subject})");
        return Ok(());
    }
    match provider.as_str() {
        "smtp2go" => {
            let template_id = env_str(env, template_id_var);
            let mut payload = json!({
                "sender": from,
                "to": [to],
                "subject": subject,
                "template_data": { "verifyURL": verify_url },
            });
            if template_id.is_empty() {
                payload["html_body"] = json!(format!(
                    "<p>Open this link to continue:</p><p><a href=\"{verify_url}\">{verify_url}</a></p>"
                ));
                payload["text_body"] = json!(verify_url);
            } else {
                payload["template_id"] = json!(template_id);
            }
            let resp = httpc::post_json(
                "https://api.smtp2go.com/v3/email/send",
                vec![("X-Smtp2go-Api-Key".into(), key), ("Accept".into(), "application/json".into())],
                &payload,
            )
            .await?;
            if resp.status >= 400 {
                return Err(ApiError::internal("Unable to send email"));
            }
        }
        "resend" => {
            let payload = json!({
                "from": from,
                "to": [to],
                "subject": subject,
                "html": format!("<p>Open this link to continue:</p><p><a href=\"{verify_url}\">{verify_url}</a></p>"),
            });
            let resp = httpc::post_json(
                "https://api.resend.com/emails",
                vec![("Authorization".into(), format!("Bearer {key}"))],
                &payload,
            )
            .await?;
            if resp.status >= 400 {
                return Err(ApiError::internal("Unable to send email"));
            }
        }
        other => {
            return Err(ApiError::internal(format!("Unsupported EMAIL_PROVIDER: {other}")));
        }
    }
    Ok(())
}

pub async fn send_reset_password_email(env: &Env, to: &str, code: &str) -> ApiResult<()> {
    let url = format!("{}/password/update?c={}", app_host(env), encode_email_code(to, code));
    send(env, to, "Donetick! Password Reset", &url, "EMAIL_RESET_TEMPLATE_ID").await
}

pub async fn send_verification_email(env: &Env, to: &str, code: &str) -> ApiResult<()> {
    let url = format!("{}/verify?c={}", app_host(env), encode_email_code(to, code));
    send(env, to, "Welcome to Donetick! Verify your email", &url, "EMAIL_VERIFY_TEMPLATE_ID").await
}
