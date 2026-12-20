//! Same-origin `postMessage` bridge for Squareora Photo Studio.
//!
//! Protocol: `squareora:photocraft-bridge:v1`
//! Incoming (host -> editor):
//! - `photocraft:command`: `{ protocol, type, requestId?, commandId, params? }`
//! - `photocraft:get_layers`: `{ protocol, type, requestId? }`
//! - `photocraft:open`: `{ protocol, type, filename, base64 }`
//!
//! Outgoing (editor -> parent):
//! - `photocraft:ready`: `{ protocol, type }`
//! - `photocraft:command_result`: `{ protocol, type, requestId, ok, result?, error? }`
//! - `photocraft:layers`: `{ protocol, type, requestId, canvasSize, layers }`

use std::sync::{Arc, Mutex, PoisonError};

use photocraft_doc::LayerContent;
use photocraft_ui_egui::PhotocraftApp;
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::closure::Closure;

const PROTOCOL: &str = "squareora:photocraft-bridge:v1";

type Inbox = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

enum BridgeRequest {
    Command {
        request_id: Option<String>,
        command_id: String,
        params: Value,
    },
    GetLayers {
        request_id: Option<String>,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Bridge {
    queue: Arc<Mutex<Vec<BridgeRequest>>>,
}

impl Bridge {
    /// Attach the same-origin `message` listener and notify the parent frame that we are ready.
    pub(crate) fn listen(ctx: egui::Context) -> Self {
        let bridge = Self::default();
        let Some(window) = web_sys::window() else {
            return bridge;
        };
        let expected_origin = window.location().origin().unwrap_or_default();
        let queue = bridge.queue.clone();

        let callback = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            // Strict same-origin check: reject messages from any other origin.
            if !expected_origin.is_empty() && event.origin() != expected_origin {
                return;
            }
            let Ok(json_str) = js_sys::JSON::stringify(&event.data()) else {
                return;
            };
            let Some(text) = json_str.as_string() else {
                return;
            };
            let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                return;
            };
            if msg.get("protocol").and_then(Value::as_str) != Some(PROTOCOL) {
                return;
            }
            let request_id = msg.get("requestId").and_then(Value::as_str).map(str::to_string);
            match msg.get("type").and_then(Value::as_str) {
                Some("photocraft:command") => {
                    if let Some(command_id) = msg.get("commandId").and_then(Value::as_str) {
                        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                        let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.push(BridgeRequest::Command {
                            request_id,
                            command_id: command_id.to_string(),
                            params,
                        });
                        // Wake eframe/egui immediately even when the cursor is over the parent AI rail.
                        ctx.request_repaint();
                    }
                }
                Some("photocraft:get_layers") => {
                    let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.push(BridgeRequest::GetLayers { request_id });
                    ctx.request_repaint();
                }
                _ => {}
            }
        });

        let _ = window.add_event_listener_with_callback("message", callback.as_ref().unchecked_ref());
        callback.forget();

        post_to_parent(&json!({
            "protocol": PROTOCOL,
            "type": "photocraft:ready"
        }));

        bridge
    }

    /// Execute any queued host requests against the live `PhotocraftApp`.
    pub(crate) fn drain(&self, app: &mut PhotocraftApp, ctx: &egui::Context, _inbox: &Inbox) {
        let pending = {
            let mut guard = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };

        for req in pending {
            match req {
                BridgeRequest::Command { request_id, command_id, params } => {
                    match photocraft_ui_egui::menus::invoke(app, ctx, &command_id, params) {
                        Ok(result) => {
                            post_to_parent(&json!({
                                "protocol": PROTOCOL,
                                "type": "photocraft:command_result",
                                "requestId": request_id,
                                "commandId": command_id,
                                "ok": true,
                                "result": result
                            }));
                        }
                        Err(err) => {
                            post_to_parent(&json!({
                                "protocol": PROTOCOL,
                                "type": "photocraft:command_result",
                                "requestId": request_id,
                                "commandId": command_id,
                                "ok": false,
                                "error": err
                            }));
                        }
                    }
                    ctx.request_repaint();
                }
                BridgeRequest::GetLayers { request_id } => {
                    let payload = snapshot_layers(app, request_id);
                    post_to_parent(&payload);
                }
            }
        }
    }
}

fn snapshot_layers(app: &PhotocraftApp, request_id: Option<String>) -> Value {
    let Some(active) = app.session.active() else {
        return json!({
            "protocol": PROTOCOL,
            "type": "photocraft:layers",
            "requestId": request_id,
            "canvasSize": null,
            "layers": []
        });
    };

    let doc = &active.doc;
    let canvas_size = format!("{}x{}", doc.size.width, doc.size.height);
    let layers: Vec<Value> = doc
        .layers
        .iter()
        .map(|layer| {
            let layer_type = match layer.content {
                LayerContent::Raster(_) => "pixel",
                LayerContent::Text(_) => "text",
                LayerContent::Adjustment(_) | LayerContent::Fill(_) => "adjustment",
                LayerContent::Shape(_) => "shape",
                LayerContent::Group(_) => "group",
                _ => "unknown",
            };
            json!({
                "id": layer.id.0.to_string(),
                "name": layer.name,
                "type": layer_type,
                "visible": layer.visible,
                "opacity": (layer.opacity * 100.0).round() as i32,
                "blendMode": format!("{:?}", layer.blend)
            })
        })
        .collect();

    json!({
        "protocol": PROTOCOL,
        "type": "photocraft:layers",
        "requestId": request_id,
        "canvasSize": canvas_size,
        "layers": layers
    })
}

fn post_to_parent(value: &Value) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Ok(parent) = window.parent() else {
        return;
    };
    let Some(parent) = parent else {
        return;
    };
    // Avoid echoing back to self when opened standalone (not in an iframe).
    if js_sys::Object::is(window.as_ref(), parent.as_ref()) {
        return;
    }
    let origin = window.location().origin().unwrap_or_else(|_| "*".to_string());
    let Ok(js_val) = js_sys::JSON::parse(&value.to_string()) else {
        return;
    };
    let _ = parent.post_message(&js_val, &origin);
}
