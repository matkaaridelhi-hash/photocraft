//! Same-origin `postMessage` bridge for Squareora Photo Studio.
//!
//! Protocol: `squareora:photocraft-bridge:v1`
//! Incoming (host -> editor):
//! - `photocraft:command`: `{ protocol, type, requestId?, commandId, params? }`
//! - `photocraft:get_layers`: `{ protocol, type, requestId? }`
//! - `photocraft:export_active`: `{ protocol, type, requestId? }`
//! - `photocraft:export_layer`: `{ protocol, type, requestId?, layerId }`
//! - `photocraft:place_image`: `{ protocol, type, requestId?, filename?, dataUrl }`
//!
//! Outgoing (editor -> parent):
//! - `photocraft:ready`: `{ protocol, type }`
//! - `photocraft:command_result`: `{ protocol, type, requestId, commandId, ok, result?, error? }`
//! - `photocraft:layers`: `{ protocol, type, requestId, canvasSize, layers }`
//! - `photocraft:canvas_export`: `{ protocol, type, requestId, ok, dataUrl?, width?, height?, error? }`
//! - `photocraft:place_result`: `{ protocol, type, requestId, ok, placedAs?, error? }`

use std::sync::{Arc, Mutex, PoisonError};

use photocraft_doc::LayerContent;
use photocraft_ui_egui::{PhotocraftApp, PlaceInbox};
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
    ExportActive {
        request_id: Option<String>,
    },
    ExportLayer {
        request_id: Option<String>,
        layer_id: String,
    },
    PlaceImage {
        request_id: Option<String>,
        filename: String,
        data_url: String,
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
                Some("photocraft:export_active") => {
                    let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.push(BridgeRequest::ExportActive { request_id });
                    ctx.request_repaint();
                }
                Some("photocraft:export_layer") => {
                    if let Some(layer_id) = msg.get("layerId").and_then(Value::as_str) {
                        let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.push(BridgeRequest::ExportLayer {
                            request_id,
                            layer_id: layer_id.to_string(),
                        });
                        ctx.request_repaint();
                    }
                }
                Some("photocraft:place_image") => {
                    if let Some(data_url) = msg.get("dataUrl").and_then(Value::as_str) {
                        let filename = msg
                            .get("filename")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("ai-layer.png")
                            .to_string();
                        let mut guard = queue.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.push(BridgeRequest::PlaceImage {
                            request_id,
                            filename,
                            data_url: data_url.to_string(),
                        });
                        ctx.request_repaint();
                    }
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
    pub(crate) fn drain(&self, app: &mut PhotocraftApp, ctx: &egui::Context, inbox: &Inbox, place_inbox: &PlaceInbox) {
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
                BridgeRequest::ExportActive { request_id } => {
                    let payload = export_active_canvas(app, request_id);
                    post_to_parent(&payload);
                }
                BridgeRequest::ExportLayer { request_id, layer_id } => {
                    let payload = export_single_layer(app, request_id, &layer_id);
                    post_to_parent(&payload);
                }
                BridgeRequest::PlaceImage { request_id, filename, data_url } => {
                    let payload = place_image_on_canvas(app, inbox, place_inbox, request_id, filename, &data_url);
                    post_to_parent(&payload);
                    ctx.request_repaint();
                }
            }
        }
    }
}

fn export_active_canvas(app: &PhotocraftApp, request_id: Option<String>) -> Value {
    let Some(active) = app.session.active() else {
        return json!({
            "protocol": PROTOCOL,
            "type": "photocraft:canvas_export",
            "requestId": request_id,
            "ok": false,
            "error": "No document is open on the canvas."
        });
    };

    let opts = photocraft_io::ExportOptions::default();
    match photocraft_io::export(&active.doc, "canvas.png", &opts) {
        Ok(result) => {
            let b64 = encode_base64(&result.bytes);
            json!({
                "protocol": PROTOCOL,
                "type": "photocraft:canvas_export",
                "requestId": request_id,
                "ok": true,
                "dataUrl": format!("data:image/png;base64,{b64}"),
                "width": active.doc.size.width,
                "height": active.doc.size.height
            })
        }
        Err(err) => json!({
            "protocol": PROTOCOL,
            "type": "photocraft:canvas_export",
            "requestId": request_id,
            "ok": false,
            "error": err.to_string()
        }),
    }
}

fn export_single_layer(app: &PhotocraftApp, request_id: Option<String>, layer_id: &str) -> Value {
    let Some(active) = app.session.active() else {
        return json!({
            "protocol": PROTOCOL,
            "type": "photocraft:canvas_export",
            "requestId": request_id,
            "ok": false,
            "error": "No document is open on the canvas."
        });
    };

    let mut temp_doc = active.doc.as_ref().clone();
    let mut found = false;
    for layer in temp_doc.layers.iter_mut() {
        let is_target = layer.id.0.to_string() == layer_id || layer.name == layer_id;
        layer.visible = is_target;
        if is_target {
            found = true;
        }
    }

    if !found {
        return json!({
            "protocol": PROTOCOL,
            "type": "photocraft:canvas_export",
            "requestId": request_id,
            "ok": false,
            "error": format!("Layer '{layer_id}' not found on the active canvas.")
        });
    }

    let opts = photocraft_io::ExportOptions::default();
    match photocraft_io::export(&temp_doc, "layer.png", &opts) {
        Ok(result) => {
            let b64 = encode_base64(&result.bytes);
            json!({
                "protocol": PROTOCOL,
                "type": "photocraft:canvas_export",
                "requestId": request_id,
                "ok": true,
                "layerId": layer_id,
                "dataUrl": format!("data:image/png;base64,{b64}"),
                "width": temp_doc.size.width,
                "height": temp_doc.size.height
            })
        }
        Err(err) => json!({
            "protocol": PROTOCOL,
            "type": "photocraft:canvas_export",
            "requestId": request_id,
            "ok": false,
            "error": err.to_string()
        }),
    }
}

fn place_image_on_canvas(
    app: &PhotocraftApp,
    inbox: &Inbox,
    place_inbox: &PlaceInbox,
    request_id: Option<String>,
    filename: String,
    data_url: &str,
) -> Value {
    let b64 = data_url
        .split_once(',')
        .map_or(data_url, |(_, rest)| rest)
        .trim();

    let Some(bytes) = decode_base64(b64) else {
        return json!({
            "protocol": PROTOCOL,
            "type": "photocraft:place_result",
            "requestId": request_id,
            "ok": false,
            "error": "Invalid base64 image payload."
        });
    };

    if let Some(active) = app.session.active() {
        let mut guard = place_inbox.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push((active.doc.id, filename, bytes));
        json!({
            "protocol": PROTOCOL,
            "type": "photocraft:place_result",
            "requestId": request_id,
            "ok": true,
            "placedAs": "layer"
        })
    } else {
        let mut guard = inbox.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push((filename, bytes));
        json!({
            "protocol": PROTOCOL,
            "type": "photocraft:place_result",
            "requestId": request_id,
            "ok": true,
            "placedAs": "document"
        })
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

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((n >> 18) & 63) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 63) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((n >> 6) & 63) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(n & 63) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';
        let c = if c_pad { 0 } else { val(chunk[2])? };
        let d = if d_pad { 0 } else { val(chunk[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if !c_pad {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if !d_pad {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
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
