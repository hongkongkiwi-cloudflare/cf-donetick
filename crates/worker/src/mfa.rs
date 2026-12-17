// MFA helpers shared by setup, login verification and disable.
use crate::db::{self, execute, first, now_iso};
use crate::error::{ApiError, ApiResult};
use serde_json::{json, Value};
use worker::*;

pub fn generate_backup_codes(count: usize) -> Vec<String> {
    const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut out = Vec::with_capacity(count);
    let mut bytes = [0u8; 8];
    for _ in 0..count {
        if getrandom::getrandom(&mut bytes).is_err() {
            for b in bytes.iter_mut() {
                *b = (js_sys::Math::random() * 255.0) as u8;
            }
        }
        let raw: String = bytes.iter().map(|b| CHARSET[(*b as usize) % CHARSET.len()] as char).collect();
        out.push(format!("{}-{}", &raw[..4], &raw[4..]));
    }
    out
}

fn normalize(code: &str) -> String {
    code.chars().filter(|c| *c != '-').flat_map(|c| c.to_uppercase()).collect()
}

fn parse_codes(raw: &str) -> Vec<String> {
    if raw.trim().is_empty() {
        return vec![];
    }
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

/// Verify a TOTP or backup code for the user and record consumed backup codes.
pub async fn verify_user_code(db: &D1Database, user_id: i64, input: &str) -> ApiResult<bool> {
    let Some(row) = first(
        db,
        "SELECT mfa_secret, mfa_backup_codes, mfa_recovery_codes_used FROM users WHERE id = ?1",
        &[json!(user_id)],
    )
    .await?
    else {
        return Err(ApiError::not_found("User not found"));
    };
    let secret = db::str_of(&row, "mfa_secret");
    if !secret.is_empty() && crate::totp::verify_totp(secret, input) {
        return Ok(true);
    }
    let backup_raw = db::str_of(&row, "mfa_backup_codes");
    if backup_raw.is_empty() {
        return Ok(false);
    }
    let backup = parse_codes(backup_raw);
    let used_raw = db::str_of(&row, "mfa_recovery_codes_used");
    let mut used = parse_codes(used_raw);
    let needle = normalize(input);
    if needle.is_empty() {
        return Ok(false);
    }
    let mut matched: Option<String> = None;
    for code in &backup {
        if normalize(code) == needle {
            matched = Some(code.clone());
            break;
        }
    }
    let Some(code) = matched else {
        return Ok(false);
    };
    if used.iter().any(|u| normalize(u) == needle) {
        return Ok(false);
    }
    used.push(code);
    let used_json = serde_json::to_string(&used).unwrap_or_else(|_| "[]".into());
    execute(
        db,
        "UPDATE users SET mfa_recovery_codes_used = ?1, updated_at = ?2 WHERE id = ?3",
        &[json!(used_json), json!(now_iso()), json!(user_id)],
    )
    .await?;
    Ok(true)
}
