use serde_json::json;
use worker::*;

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub code: Option<String>,
}

pub type ApiResult<T> = std::result::Result<T, ApiError>;

impl ApiError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self { status, message: message.into(), code: None }
    }
    pub fn bad_request(m: impl Into<String>) -> Self {
        Self::new(400, m)
    }
    pub fn unauthorized(m: impl Into<String>) -> Self {
        Self::new(401, m)
    }
    pub fn forbidden(m: impl Into<String>) -> Self {
        Self::new(403, m)
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        Self::new(404, m)
    }
    pub fn conflict(m: impl Into<String>) -> Self {
        Self::new(409, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(500, m)
    }
    pub fn coded(mut self, code: &str) -> Self {
        self.code = Some(code.to_string());
        self
    }

    pub fn to_response(&self) -> Response {
        let mut body = json!({ "error": self.message });
        if let Some(code) = &self.code {
            body["code"] = json!(code);
        }
        let mut resp = Response::from_json(&body)
            .unwrap_or_else(|_| Response::empty().unwrap_or_else(|_| unreachable!()))
            .with_status(self.status);
        let _ = resp.headers_mut().set("content-type", "application/json");
        resp
    }
}

impl From<worker::Error> for ApiError {
    fn from(e: worker::Error) -> Self {
        ApiError::internal(e.to_string())
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(e: serde_json::Error) -> Self {
        ApiError::bad_request(e.to_string())
    }
}

impl From<ApiError> for Response {
    fn from(e: ApiError) -> Self {
        e.to_response()
    }
}
