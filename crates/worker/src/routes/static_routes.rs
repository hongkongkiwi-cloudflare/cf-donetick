// Static frontend and Swagger routes. Frontend files are served from the
// ASSETS R2 bucket under the `static/` prefix (or a single empty placeholder
// when nothing is uploaded). Swagger serves the OpenAPI document embedded in
// the Worker plus a minimal Swagger UI page.
use crate::error::{ApiError, ApiResult};
use worker::*;

const SWAGGER_JSON: &str = include_str!("../../assets/swagger.json");

fn encode_uri_path(p: &str) -> String {
    p.split('/')
        .map(|seg| {
            let mut out = String::new();
            for b in seg.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                    out.push(b as char);
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn fetch_static(env: &Env, path: &str) -> Result<Option<Response>> {
    let key = if path.is_empty() || path == "index.html" {
        "static/index.html".to_string()
    } else {
        format!("static/{}", path.trim_start_matches('/'))
    };
    let bucket = match env.bucket("ASSETS") {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    let obj = match bucket.get(&key).execute().await? {
        Some(o) => o,
        None => return Ok(None),
    };
    let content_type = obj
        .http_metadata()
        .content_type
        .unwrap_or_else(|| guess_type(&key).to_string());
    let bytes = match obj.body() {
        Some(b) => b.bytes().await?,
        None => return Ok(None),
    };
    let headers = Headers::new();
    headers.set("Content-Type", &content_type)?;
    if path.starts_with("assets/") {
        headers.set("Cache-Control", "public, max-age=31536000, immutable")?;
    } else {
        headers.set("Cache-Control", "no-cache")?;
    }
    Ok(Some(Response::from_bytes(bytes)?.with_headers(headers)))
}

fn guess_type(key: &str) -> &'static str {
    match key.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "map" => "application/json",
        _ => "application/octet-stream",
    }
}

/// GET / and any non-API path — serve the SPA from R2, falling back to index.html.
pub async fn serve_frontend(_req: Request, env: Env, path: &str) -> ApiResult<Response> {
    if let Some(resp) = fetch_static(&env, path).await.map_err(|e| ApiError::internal(e.to_string()))? {
        return Ok(resp);
    }
    if let Some(resp) = fetch_static(&env, "index.html").await.map_err(|e| ApiError::internal(e.to_string()))? {
        return Ok(resp);
    }
    let html = "<!doctype html><html><head><title>Donetick</title></head><body><h1>Donetick Worker</h1><p>Upload the frontend build to the ASSETS bucket under <code>static/</code> to serve it here.</p></body></html>";
    let mut resp = Response::ok(html)?;
    resp.headers_mut().set("Content-Type", "text/html; charset=utf-8")?;
    Ok(resp)
}

/// GET /swagger/*any — serve the OpenAPI document when requested, else a Swagger UI page.
pub async fn swagger(_req: Request, _env: Env, rest: &str) -> ApiResult<Response> {
    if rest.ends_with("doc.json") || rest.ends_with("swagger.json") {
        let mut resp = Response::ok(SWAGGER_JSON)?;
        resp.headers_mut().set("Content-Type", "application/json")?;
        return Ok(resp);
    }
    let html = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Donetick API Docs</title>
<link rel="stylesheet" href="https://unpkg.com/swagger-ui-dist@5/swagger-ui.css"></head>
<body><div id="swagger-ui"></div>
<script src="https://unpkg.com/swagger-ui-dist@5/swagger-ui-bundle.js"></script>
<script>window.onload=function(){window.ui=SwaggerUIBundle({url:'/swagger/doc.json',dom_id:'#swagger-ui'});};</script>
</body></html>"#;
    let mut resp = Response::ok(html)?;
    resp.headers_mut().set("Content-Type", "text/html; charset=utf-8")?;
    Ok(resp)
}

pub fn asset_path_from_url(url: &str) -> String {
    encode_uri_path(url)
}
