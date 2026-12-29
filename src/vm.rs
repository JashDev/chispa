//! A minimal Dart VM service client (JSON-RPC over a local websocket), for the few calls the
//! flutter daemon does not expose.

use serde_json::{Value, json};
use tungstenite::Message;

/// Calls one VM service method and returns its `result`.
pub fn call(ws_uri: &str, method: &str, params: Value) -> Result<Value, String> {
    let (mut sock, _) = tungstenite::connect(ws_uri).map_err(|e| format!("vm service {ws_uri}: {e}"))?;
    let req = json!({ "jsonrpc": "2.0", "id": "chispa", "method": method, "params": params });
    sock.send(Message::Text(req.to_string().into()))
        .map_err(|e| e.to_string())?;
    loop {
        match sock.read().map_err(|e| e.to_string())? {
            Message::Text(t) => {
                let v: Value = serde_json::from_str(&t).map_err(|e| e.to_string())?;
                if v["id"] == "chispa" {
                    let _ = sock.close(None);
                    return match v.get("error") {
                        Some(e) => Err(format!("{method}: {e}")),
                        None => Ok(v["result"].clone()),
                    };
                }
            }
            Message::Close(_) => return Err(format!("{method}: vm service closed")),
            _ => {}
        }
    }
}
