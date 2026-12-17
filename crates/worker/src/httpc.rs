// Outbound HTTP helpers built on the Workers fetch API.
use crate::error::{ApiError, ApiResult};
use serde_json::Value;
use wasm_bindgen::JsValue;
use worker::*;

pub struct HttpResp {
    pub status: u16,
    pub body: Value,
    pub text: String,
}

pub async fn request(
    method: Method,
    url: &str,
    headers: Vec<(String, String)>,
    body: Option<String>,
) -> ApiResult<HttpResp> {
    let mut h = Headers::new();
    for (k, v) in headers {
        h.set(&k, &v).map_err(|e| ApiError::internal(e.to_string()))?;
    }
    let mut init = RequestInit::new();
    init.with_method(method)
        .with_headers(h)
        .with_body(body.map(|b| JsValue::from_str(&b)));
    let req = Request::new_with_init(url, &init)
        .map_err(|e| ApiError::internal(format!("outbound request failed: {e}")))?;
    let mut resp = Fetch::Request(req)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("outbound fetch failed: {e}")))?;
    let status = resp.status_code();
    let text = resp.text().await.unwrap_or_default();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Ok(HttpResp { status, body, text })
}

pub async fn post_json(url: &str, headers: Vec<(String, String)>, body: &Value) -> ApiResult<HttpResp> {
    let mut h = headers;
    h.push(("Content-Type".into(), "application/json".into()));
    request(Method::Post, url, h, Some(body.to_string())).await
}

pub async fn post_form(url: &str, headers: Vec<(String, String)>, form: &[(&str, &str)]) -> ApiResult<HttpResp> {
    let mut h = headers;
    h.push(("Content-Type".into(), "application/x-www-form-urlencoded".into()));
    let body = form
        .iter()
        .map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    request(Method::Post, url, h, Some(body)).await
}

pub async fn get_json(url: &str, headers: Vec<(String, String)>) -> ApiResult<HttpResp> {
    request(Method::Get, url, headers, None).await
}

pub async fn delete(url: &str, headers: Vec<(String, String)>) -> ApiResult<HttpResp> {
    request(Method::Delete, url, headers, None).await
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub fn base64_url(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}
