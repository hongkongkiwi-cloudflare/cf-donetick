// Durable Object realtime hub: one object per circle fans events out to
// connected WebSocket clients. The D1 realtime_events table still backs the
// SSE fallback and replay.
use crate::db::now_iso;
use serde_json::{json, Value};
use worker::*;

#[durable_object]
pub struct RealtimeHub {
    state: State,
    env: Env,
}

impl DurableObject for RealtimeHub {
    fn new(state: State, env: Env) -> Self {
        Self { state, env }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        let path = req.url().map(|u| u.path().to_string()).unwrap_or_default();
        if path.ends_with("/publish") {
            let body: Value = req.json().await.unwrap_or(Value::Null);
            let text = body.to_string();
            let sockets = self.state.get_websockets();
            let mut delivered = 0usize;
            for ws in &sockets {
                if ws.send_with_str(&text).is_ok() {
                    delivered += 1;
                }
            }
            return Response::from_json(&json!({ "delivered": delivered }));
        }
        let upgrade = req
            .headers()
            .get("Upgrade")
            .ok()
            .flatten()
            .unwrap_or_default();
        if upgrade.eq_ignore_ascii_case("websocket") {
            let pair = WebSocketPair::new()?;
            self.state.accept_web_socket(&pair.server);
            let hello = json!({
                "type": "connection.established",
                "data": { "timestamp": now_iso() },
            })
            .to_string();
            let _ = pair.server.send_with_str(&hello);
            return Response::from_websocket(pair.client);
        }
        Response::ok("Donetick realtime hub")
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        if let WebSocketIncomingMessage::String(text) = message {
            if text.trim() == "ping" {
                let _ = ws.send_with_str("{\"type\":\"pong\"}");
            }
        }
        Ok(())
    }

    async fn websocket_close(
        &self,
        _ws: WebSocket,
        _code: usize,
        _reason: String,
        _was_clean: bool,
    ) -> Result<()> {
        Ok(())
    }

    async fn websocket_error(&self, _ws: WebSocket, _error: Error) -> Result<()> {
        Ok(())
    }
}

/// Push an event to the circle's Durable Object hub, if the binding exists.
pub async fn publish_to_hub(env: &Env, circle_id: i64, event: &Value) {
    let Ok(namespace) = env.durable_object("REALTIME") else {
        return;
    };
    let Ok(stub) = namespace.get_by_name(&circle_id.to_string()) else {
        return;
    };
    let body = event.to_string();
    let body_val = wasm_bindgen::JsValue::from_str(&body);
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(body_val));
    let Ok(req) = Request::new_with_init("https://realtime.internal/publish", &init) else {
        return;
    };
    let _ = stub.fetch_with_request(req).await;
}
